//! Provider authentication CLI subcommands.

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
    AuthAccountParams, AuthChallengeParams, AuthLoginParams, AuthLoginResult, AuthLogoutResult,
    AuthStatusResult, HOST_METHOD_LOG, HOST_METHOD_NOTICE, HostCallback, HostNoticeParams,
    METHOD_AUTH_CHALLENGE, PluginClient, PluginConfig, RpcError,
};
use ox_core::trust::TrustDecision;
use ox_sys::sync::lock_unpoisoned;
use serde_json::{Value, json};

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
    /// Path to an `ox` TOML configuration file.
    #[arg(long, env = "OX_CONFIG", global = true)]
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
    let source = resolve_config_source(args.config, resolve_default_config_path()).ok_or_else(
        || {
            anyhow!(
                "no configuration file found. Pass --config <path> or create ~/.config/ox/config.toml."
            )
        },
    )?;
    let path = source.path().display();
    let loaded = source
        .load()
        .with_context(|| format!("failed to load configuration from {path}"))?;
    let resolved = resolve_auth_provider_from_config(&loaded, args.action.requested_provider())?;
    let env = ProcessPluginDiscoveryEnv::from_process();
    let referenced = [resolved.plugin_name.clone()];
    let ctx = env.context(&workdir, trust, &referenced);
    let configured = merge_inline_plugin_tables(
        &loaded.config.plugins,
        &loaded.config.mcp,
        &loaded.config.guard,
    )?;
    let plugin_cfg = resolve_auth_plugin_config(&resolved.plugin_name, &configured, &ctx)?;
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
    let preferred_provider = loaded
        .config
        .default_model
        .as_deref()
        .and_then(|model_key| loaded.config.models.get(model_key))
        .map(|model_cfg| model_cfg.provider.as_str());
    resolve_auth_provider(
        &loaded.config.providers,
        preferred_provider,
        requested_provider,
    )
    .map_err(anyhow::Error::msg)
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
    let callback = Arc::new(CliAuthHostCallback {
        stderr: Mutex::new(stderr),
    });
    let client = PluginClient::spawn(plugin_cfg, callback)
        .await
        .with_context(|| format!("failed to start auth plugin `{plugin_name}`"))?;
    if !client.negotiated_protocol().capabilities.provider_auth {
        _ = client.shutdown().await;
        bail!("plugin `{plugin_name}` does not advertise `provider_auth` capability");
    }
    Ok(Arc::new(client))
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

    use ox_core::client::ResolvedAuthProvider;
    use ox_core::config::{Config, LoadedConfig, ModelConfig, ProviderConfig, ProviderWire};
    use ox_core::plugin::PluginConfig;
    use ox_core::test_support::TEST_MODEL;
    use serde_json::Value;
    use tempfile::TempDir;

    use super::{AuthCommand, execute_auth_action, resolve_auth_provider_from_config};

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
            extra_ca_certs: Vec::new(),
            no_proxy: false,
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
}
