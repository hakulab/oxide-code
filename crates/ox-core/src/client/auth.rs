//! Provider credential caching, header merging, and single-flight refresh.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use ox_protocol::plugin::{AuthResolveParams, ProviderWireHints};
use ox_sys::sync::{read_unpoisoned, write_unpoisoned};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName};
use tokio::sync::Mutex;

use super::anthropic::DEFAULT_ANTHROPIC_VERSION;
use super::{ClientError, has_extra_header, header_name, header_value};
use crate::config::{ProviderConfig, ProviderWire, ResolvedCredential, unix_secs_to_system_time};
use crate::plugin::PluginClient;

/// Margin before `expires_at` at which cached credentials are proactively refreshed.
pub(crate) const EARLY_REFRESH_WINDOW: Duration = Duration::from_secs(60);

/// Registry of active plugins advertising `provider_auth`, indexed by plugin manifest name.
#[derive(Clone, Default)]
pub struct AuthPluginRegistry {
    plugins: Arc<RwLock<BTreeMap<String, Arc<PluginClient>>>>,
}

impl AuthPluginRegistry {
    /// Creates an empty provider-auth plugin registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the registry contents with all clients in `clients` whose negotiated protocol
    /// advertises `provider_auth`.
    pub fn sync_from_clients(&self, clients: &[Arc<PluginClient>]) {
        *write_unpoisoned(&self.plugins) = collect_auth_clients(clients);
    }

    /// Returns the registered provider-auth plugin client for `plugin_name`, if available.
    #[must_use]
    pub fn get(&self, plugin_name: &str) -> Option<Arc<PluginClient>> {
        read_unpoisoned(&self.plugins).get(plugin_name).cloned()
    }

    /// Returns the sorted names of currently registered provider-auth plugins.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        read_unpoisoned(&self.plugins).keys().cloned().collect()
    }
}

impl fmt::Debug for AuthPluginRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthPluginRegistry")
            .field("plugins", &self.names())
            .finish()
    }
}

fn collect_auth_clients(clients: &[Arc<PluginClient>]) -> BTreeMap<String, Arc<PluginClient>> {
    let mut next = BTreeMap::new();
    for client in clients {
        if client.negotiated_protocol().capabilities.provider_auth {
            _ = next.insert(client.name(), Arc::clone(client));
        }
    }
    next
}

/// Provider selected for interactive authentication commands (`ox auth`, TUI `/login`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAuthProvider {
    /// Configured `[providers.<name>]` key.
    pub provider_name: String,
    /// Configured `auth_plugin` manifest name.
    pub plugin_name: String,
    /// Optional `auth_account` selector from `[providers.<name>]`.
    pub account: Option<String>,
}

/// Resolves which configured provider to target for an auth operation.
///
/// Precedence:
/// 1. Explicit `requested_provider` (must exist and set a non-empty `auth_plugin`).
/// 2. `preferred_provider` (such as the active or default model's provider) when it sets
///    `auth_plugin`.
/// 3. The sole provider in `providers` that sets `auth_plugin`.
///
/// # Errors
///
/// Returns a user-facing error message when the requested provider is unknown or has no
/// `auth_plugin`, when no provider configures `auth_plugin`, or when multiple providers configure
/// `auth_plugin` without an unambiguous selection.
pub fn resolve_auth_provider(
    providers: &BTreeMap<String, ProviderConfig>,
    preferred_provider: Option<&str>,
    requested_provider: Option<&str>,
) -> Result<ResolvedAuthProvider, String> {
    if let Some(name) = requested_provider.map(str::trim).filter(|s| !s.is_empty()) {
        let Some(cfg) = providers.get(name) else {
            return Err(format_unknown_provider_error(name, providers));
        };
        let Some(plugin_name) = cfg.configured_auth_plugin() else {
            return Err(format!(
                "provider `{name}` does not configure `auth_plugin`"
            ));
        };
        return Ok(ResolvedAuthProvider {
            provider_name: name.to_owned(),
            plugin_name: plugin_name.to_owned(),
            account: cfg.auth_account.clone(),
        });
    }

    if let Some(preferred) = preferred_provider.map(str::trim).filter(|s| !s.is_empty())
        && let Some(cfg) = providers.get(preferred)
        && let Some(plugin_name) = cfg.configured_auth_plugin()
    {
        return Ok(ResolvedAuthProvider {
            provider_name: preferred.to_owned(),
            plugin_name: plugin_name.to_owned(),
            account: cfg.auth_account.clone(),
        });
    }

    let mut configured: Vec<(&str, &str, Option<String>)> = providers
        .iter()
        .filter_map(|(name, cfg)| {
            let plugin = cfg.configured_auth_plugin()?;
            Some((name.as_str(), plugin, cfg.auth_account.clone()))
        })
        .collect();

    match configured.len() {
        1 => {
            let (provider_name, plugin_name, account) = configured.remove(0);
            Ok(ResolvedAuthProvider {
                provider_name: provider_name.to_owned(),
                plugin_name: plugin_name.to_owned(),
                account,
            })
        }

        0 => Err(
            "no provider configures `auth_plugin`. Set `auth_plugin = \"auth-openai\"` under `[providers.<name>]` in config.toml."
                .to_owned(),
        ),

        _ => {
            let names: Vec<&str> = configured.iter().map(|(name, _, _)| *name).collect();
            let listed = names.join(", ");
            let example = names[0];
            Err(format!(
                "multiple providers configure `auth_plugin` ({listed}). Specify one explicitly (for example `{example}`)."
            ))
        }
    }
}

fn format_unknown_provider_error(
    name: &str,
    providers: &BTreeMap<String, ProviderConfig>,
) -> String {
    if providers.is_empty() {
        return format!("provider `{name}` not found (no providers configured)");
    }
    let available: Vec<&str> = providers.keys().map(String::as_str).collect();
    let listed = available.join(", ");
    format!("provider `{name}` not found (configured providers: {listed})")
}

/// Formats an optional account label and identifier for human-readable status output.
#[must_use]
pub fn format_auth_account(label: Option<&str>, id: Option<&str>) -> Option<String> {
    let label = label.map(str::trim).filter(|s| !s.is_empty());
    let id = id.map(str::trim).filter(|s| !s.is_empty());
    match (label, id) {
        (Some(label), Some(id)) if label != id => Some(format!("{label} ({id})")),
        (Some(label), _) => Some(label.to_owned()),
        (None, Some(id)) => Some(id.to_owned()),
        (None, None) => None,
    }
}

/// Formats a user-facing completion summary for a successful `auth/login` result.
#[must_use]
pub fn format_auth_login_summary(
    provider_name: &str,
    res: &ox_protocol::plugin::AuthLoginResult,
    expiry_suffix: Option<&str>,
) -> String {
    if let Some(msg) = res
        .message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return msg.to_owned();
    }
    let mut line = format!("Authenticated provider `{provider_name}`");
    if let Some(account) =
        format_auth_account(res.account_label.as_deref(), res.account_id.as_deref())
    {
        line.push_str(" (");
        line.push_str(&account);
        line.push(')');
    }
    if let Some(expiry) = expiry_suffix {
        line.push_str(", expires ");
        line.push_str(expiry);
    }
    line.push('.');
    line
}

/// Resolved per-request headers, transport overrides, and provenance metadata.
#[derive(Clone)]
pub(crate) struct ResolvedRequestAuth {
    /// Merged per-request HTTP headers to attach.
    pub headers: HeaderMap,
    /// Optional provider API base URL override supplied by dynamic authentication.
    pub base_url: Option<String>,
    /// Effective wire-shaping hints merged from static config and dynamic authentication.
    pub wire_hints: ProviderWireHints,
    /// Whether the active credential came from dynamic authentication (`auth_plugin` or
    /// `auth_command`).
    pub from_dynamic_auth: bool,
    /// Cache generation observed when these headers were built.
    pub generation: u64,
}

impl fmt::Debug for ResolvedRequestAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let header_names: Vec<&str> = self.headers.keys().map(HeaderName::as_str).collect();
        f.debug_struct("ResolvedRequestAuth")
            .field("headers", &header_names)
            .field("base_url", &self.base_url)
            .field("wire_hints", &self.wire_hints)
            .field("from_dynamic_auth", &self.from_dynamic_auth)
            .field("generation", &self.generation)
            .finish()
    }
}

/// Per-wire credential cache with TTL early-refresh and single-flight HTTP 401 refresh.
#[derive(Clone)]
pub(crate) struct CredentialCache {
    state: Arc<Mutex<CacheState>>,
    provider_name: Option<String>,
    auth_registry: Option<AuthPluginRegistry>,
}

#[derive(Default)]
struct CacheState {
    entry: Option<ResolvedCredential>,
    generation: u64,
    last_forced_refresh_generation: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CredentialSource {
    Static,
    AuthPlugin,
    AuthCommand,
}

impl CredentialSource {
    const fn is_dynamic(self) -> bool {
        matches!(self, Self::AuthPlugin | Self::AuthCommand)
    }
}

impl Default for CredentialCache {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for CredentialCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CredentialCache")
            .field("provider_name", &self.provider_name)
            .field("has_auth_registry", &self.auth_registry.is_some())
            .finish_non_exhaustive()
    }
}

impl CredentialCache {
    /// Creates an empty credential cache without an auth plugin registry.
    pub(crate) fn new() -> Self {
        Self::with_auth(None, None)
    }

    /// Creates an empty credential cache wired to an optional provider name and
    /// [`AuthPluginRegistry`].
    pub(crate) fn with_auth(
        provider_name: Option<String>,
        auth_registry: Option<AuthPluginRegistry>,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(CacheState::default())),
            provider_name,
            auth_registry,
        }
    }

    /// Returns the configured provider alias associated with this cache, if any.
    pub(crate) fn provider_name(&self) -> Option<&str> {
        self.provider_name.as_deref()
    }

    /// Resolves request headers and transport metadata for `config`, reusing a fresh cached
    /// `auth_command` credential when available and delegating `auth_plugin` directly.
    pub(crate) async fn resolve(
        &self,
        config: &ProviderConfig,
    ) -> Result<ResolvedRequestAuth, ClientError> {
        self.resolve_with(config, SystemTime::now, |var| std::env::var(var).ok())
            .await
    }

    /// Resolves request headers for `config` using custom clock and environment lookup hooks.
    async fn resolve_with(
        &self,
        config: &ProviderConfig,
        now: impl FnOnce() -> SystemTime,
        env_lookup: impl FnOnce(&str) -> Option<String>,
    ) -> Result<ResolvedRequestAuth, ClientError> {
        if config.configured_auth_plugin().is_none()
            && config.auth_command.is_none()
            && has_existing_auth_header(config, config.wire.auth_header_names())
        {
            let headers = build_request_headers(config, None)?;
            return Ok(ResolvedRequestAuth {
                headers,
                base_url: None,
                wire_hints: config.wire_hints,
                from_dynamic_auth: false,
                generation: 0,
            });
        }

        self.resolve_or_refresh(config, None, now, env_lookup).await
    }

    /// Refreshes credentials after an HTTP 401 response using single-flight deduplication keyed by
    /// `failed_generation`.
    pub(crate) async fn refresh_after_unauthorized(
        &self,
        config: &ProviderConfig,
        failed_generation: u64,
    ) -> Result<ResolvedRequestAuth, ClientError> {
        self.resolve_or_refresh(config, Some(failed_generation), SystemTime::now, |var| {
            std::env::var(var).ok()
        })
        .await
    }

    async fn resolve_or_refresh(
        &self,
        config: &ProviderConfig,
        failed_generation: Option<u64>,
        now: impl FnOnce() -> SystemTime,
        env_lookup: impl FnOnce(&str) -> Option<String>,
    ) -> Result<ResolvedRequestAuth, ClientError> {
        let mut guard = self.state.lock().await;
        let now = now();
        if config.configured_auth_plugin().is_none()
            && failed_generation != Some(guard.generation)
            && let Some(cached) = &guard.entry
            && cached.is_fresh_at(now, EARLY_REFRESH_WINDOW)
        {
            let generation = guard.generation;
            let credential = cached.clone();
            drop(guard);
            let headers = build_request_headers(config, Some((&credential, true)))?;
            return Ok(ResolvedRequestAuth {
                headers,
                base_url: credential.base_url,
                wire_hints: merge_wire_hints(config.wire_hints, credential.wire_hints),
                from_dynamic_auth: true,
                generation,
            });
        }

        let force_refresh = failed_generation
            .is_some_and(|failed_gen| guard.last_forced_refresh_generation <= failed_gen);
        if force_refresh {
            guard.entry = None;
        }
        self.refresh_locked(&mut guard, config, force_refresh, env_lookup)
            .await
    }

    async fn refresh_locked(
        &self,
        guard: &mut CacheState,
        config: &ProviderConfig,
        force_refresh: bool,
        env_lookup: impl FnOnce(&str) -> Option<String>,
    ) -> Result<ResolvedRequestAuth, ClientError> {
        let resolved = self
            .resolve_credential(config, force_refresh, || {
                env_lookup(config.wire.fallback_env_var())
            })
            .await?;
        if let Some((credential, source)) = resolved {
            let from_dynamic_auth = source.is_dynamic();
            let headers = build_request_headers(config, Some((&credential, from_dynamic_auth)))?;
            let base_url = credential.base_url.clone();
            let wire_hints = merge_wire_hints(config.wire_hints, credential.wire_hints);
            guard.generation = guard.generation.wrapping_add(1);
            let generation = guard.generation;
            if force_refresh {
                guard.last_forced_refresh_generation = generation;
            }
            guard.entry = (source == CredentialSource::AuthCommand).then_some(credential);
            Ok(ResolvedRequestAuth {
                headers,
                base_url,
                wire_hints,
                from_dynamic_auth,
                generation,
            })
        } else {
            let headers = build_request_headers(config, None)?;
            guard.entry = None;
            Ok(ResolvedRequestAuth {
                headers,
                base_url: None,
                wire_hints: config.wire_hints,
                from_dynamic_auth: false,
                generation: guard.generation,
            })
        }
    }

    async fn resolve_credential(
        &self,
        config: &ProviderConfig,
        force_refresh: bool,
        env_fallback: impl FnOnce() -> Option<String>,
    ) -> Result<Option<(ResolvedCredential, CredentialSource)>, ClientError> {
        if let Some(credential) = config.resolve_static_credential().await? {
            return Ok(Some((credential, CredentialSource::Static)));
        }

        if let Some(plugin_name) = config.configured_auth_plugin() {
            let credential = self
                .resolve_via_auth_plugin(plugin_name, config, force_refresh)
                .await?;
            return Ok(Some((credential, CredentialSource::AuthPlugin)));
        }

        if let Some(credential) = config.resolve_auth_command_credential().await? {
            return Ok(Some((credential, CredentialSource::AuthCommand)));
        }

        if let Some(env_key) = env_fallback() {
            let trimmed = env_key.trim();
            if !trimmed.is_empty() {
                return Ok(Some((
                    ResolvedCredential::from_token(trimmed),
                    CredentialSource::Static,
                )));
            }
        }

        Ok(None)
    }

    async fn resolve_via_auth_plugin(
        &self,
        plugin_name: &str,
        config: &ProviderConfig,
        force_refresh: bool,
    ) -> Result<ResolvedCredential, ClientError> {
        let Some(client) = self
            .auth_registry
            .as_ref()
            .and_then(|registry| registry.get(plugin_name))
        else {
            return Err(ClientError::Auth(format!(
                "provider auth plugin `{plugin_name}` is not available; ensure the plugin is enabled and running"
            )));
        };

        let provider = self
            .provider_name
            .clone()
            .unwrap_or_else(|| config.wire.as_str().to_owned());
        let params = AuthResolveParams {
            provider: provider.clone(),
            wire: config.wire.as_str().to_owned(),
            force_refresh,
            account: config.auth_account.clone(),
        };

        let result = client.auth_resolve(&params).await.map_err(|err| {
            if err.is_auth_required() {
                ClientError::Auth(format!(
                    "authentication required for provider `{provider}` (plugin `{plugin_name}`); run `ox auth login {provider}` or `/login` to sign in"
                ))
            } else {
                ClientError::Auth(format!(
                    "auth plugin `{plugin_name}` failed to resolve credentials: {err}"
                ))
            }
        })?;

        let token = result.token.and_then(|raw| {
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });
        let base_url = result.base_url.and_then(|raw| {
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });
        let expires_at = result
            .expires_at
            .map(|secs| {
                unix_secs_to_system_time(secs).ok_or_else(|| {
                    ClientError::Auth(format!(
                        "auth plugin `{plugin_name}` returned an out-of-range expires_at timestamp"
                    ))
                })
            })
            .transpose()?;

        if token.is_none() && result.headers.is_empty() {
            return Err(ClientError::Auth(format!(
                "auth plugin `{plugin_name}` returned neither a token nor authentication headers"
            )));
        }

        Ok(ResolvedCredential {
            token,
            headers: result.headers,
            base_url,
            expires_at,
            wire_hints: result.wire_hints.unwrap_or_default(),
        })
    }
}

fn has_existing_auth_header(config: &ProviderConfig, existing_auth_headers: &[&str]) -> bool {
    existing_auth_headers
        .iter()
        .any(|name| has_extra_header(config, name))
}

/// Builds per-request headers in unified precedence order:
/// `credential.headers` > `credential.token` > `config.extra_headers` > wire default headers.
///
/// All request headers are resolved together here so that when a higher-priority credential
/// supplies authentication, any lower-priority static authentication header in
/// `config.extra_headers` (including a different auth scheme on wires that accept multiple) is
/// suppressed instead of sent alongside it. When neither `config.auth_plugin` nor
/// `config.auth_command` is configured and `config.extra_headers` already supplies an
/// authentication header, [`CredentialCache::resolve`] skips static / env credential resolution
/// and passes `credential = None`.
fn build_request_headers(
    config: &ProviderConfig,
    credential: Option<(&ResolvedCredential, bool)>,
) -> Result<HeaderMap, ClientError> {
    let mut headers = HeaderMap::new();
    let auth_header_names = config.wire.auth_header_names();

    for &(name, value) in wire_default_headers(config.wire) {
        headers.insert(header_name(name)?, header_value(name, value)?);
    }

    let cred_supplies_header_auth = credential.is_some_and(|(cred, _)| {
        auth_header_names.iter().any(|existing| {
            cred.headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case(existing))
        })
    });
    let cred_supplies_auth =
        cred_supplies_header_auth || credential.is_some_and(|(cred, _)| cred.token.is_some());

    for (name, value) in &config.extra_headers {
        let is_auth_header = auth_header_names
            .iter()
            .any(|auth| name.eq_ignore_ascii_case(auth));
        if cred_supplies_auth && is_auth_header {
            continue;
        }
        headers.insert(header_name(name)?, header_value(name, value)?);
    }

    if let Some((cred, from_dynamic_auth)) = credential {
        if !cred_supplies_header_auth && let Some(token) = &cred.token {
            let (name, raw) = match (config.wire, from_dynamic_auth) {
                (ProviderWire::Anthropic, _) => ("x-api-key", token.clone()),
                (ProviderWire::Google, false) => ("x-goog-api-key", token.clone()),
                (ProviderWire::Google, true) | (ProviderWire::OpenAi, _) => {
                    (AUTHORIZATION.as_str(), format!("Bearer {token}"))
                }
            };
            headers.insert(header_name(name)?, header_value(name, &raw)?);
        }

        for (name, value) in &cred.headers {
            headers.insert(header_name(name)?, header_value(name, value)?);
        }
    }

    Ok(headers)
}

fn wire_default_headers(wire: ProviderWire) -> &'static [(&'static str, &'static str)] {
    match wire {
        ProviderWire::Anthropic => &[("anthropic-version", DEFAULT_ANTHROPIC_VERSION)],
        ProviderWire::Google | ProviderWire::OpenAi => &[],
    }
}

const fn merge_wire_hints(
    static_hints: ProviderWireHints,
    dynamic_hints: ProviderWireHints,
) -> ProviderWireHints {
    ProviderWireHints {
        omit_max_output_tokens: static_hints.omit_max_output_tokens
            || dynamic_hints.omit_max_output_tokens,
        require_instructions: static_hints.require_instructions
            || dynamic_hints.require_instructions,
    }
}

#[cfg(test)]
pub(super) async fn resolve_with_env_fallback(
    config: &ProviderConfig,
    fallback: impl FnOnce() -> Option<String>,
) -> Result<Option<(ResolvedCredential, bool)>, ClientError> {
    CredentialCache::new()
        .resolve_credential(config, false, fallback)
        .await
        .map(|opt| opt.map(|(cred, source)| (cred, source.is_dynamic())))
}

#[cfg(test)]
pub(super) fn read_counter(path: &std::path::Path) -> usize {
    std::fs::read_to_string(path)
        .expect("counter file should exist")
        .lines()
        .count()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::UNIX_EPOCH;

    use tempfile::tempdir;

    use super::*;
    use crate::plugin::{
        AuthResolveResult, METHOD_AUTH_RESOLVE, PluginCapabilities, PluginManifest, RpcError,
    };
    use crate::test_support::{
        ScriptedPlugin, ScriptedReply, fixture_script, test_provider_config,
    };

    #[tokio::test]
    async fn cache_reuses_credential_for_lifetime_when_expires_at_omitted() {
        let dir = tempdir().unwrap();
        let counter = dir.path().join("count");
        let cfg = counter_config(&counter, None, None);
        let clock = Arc::new(AtomicU64::new(1_700_000_000));
        let cache = CredentialCache::new();

        let first = resolve_at(&cache, &cfg, &clock).await.unwrap();
        assert!(first.from_dynamic_auth);
        assert_eq!(first.generation, 1);
        assert_eq!(
            header_map(&first.headers)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer tok-1")
        );

        clock.store(2_000_000_000, Ordering::SeqCst);
        let second = resolve_at(&cache, &cfg, &clock).await.unwrap();
        assert_eq!(second.generation, 1);
        assert_eq!(
            header_map(&second.headers)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer tok-1")
        );
        assert_eq!(read_counter(&counter), 1);
    }

    #[tokio::test]
    async fn cache_refreshes_at_early_refresh_boundary() {
        let dir = tempdir().unwrap();
        let counter = dir.path().join("count");
        let exp = 1_700_000_000u64;
        let cfg = counter_config(&counter, None, Some(exp));
        let clock = Arc::new(AtomicU64::new(exp - 120));
        let cache = CredentialCache::new();

        let initial = resolve_at(&cache, &cfg, &clock).await.unwrap();
        assert_eq!(
            header_map(&initial.headers)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer tok-1")
        );
        assert_eq!(read_counter(&counter), 1);

        clock.store(exp - 61, Ordering::SeqCst);
        let still_fresh = resolve_at(&cache, &cfg, &clock).await.unwrap();
        assert_eq!(still_fresh.generation, 1);
        assert_eq!(
            header_map(&still_fresh.headers)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer tok-1")
        );
        assert_eq!(read_counter(&counter), 1);

        clock.store(exp - 60, Ordering::SeqCst);
        let refreshed = resolve_at(&cache, &cfg, &clock).await.unwrap();
        assert_eq!(refreshed.generation, 2);
        assert_eq!(
            header_map(&refreshed.headers)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer tok-2")
        );
        assert_eq!(read_counter(&counter), 2);
    }

    #[tokio::test]
    async fn debug_redacts_cache_and_resolved_auth_secrets() {
        let dir = tempdir().unwrap();
        let counter = dir.path().join("count");
        let cfg = counter_config(&counter, None, None);
        let cache = CredentialCache::new();

        let resolved = cache.resolve(&cfg).await.unwrap();
        let cache_debug = format!("{cache:?}");
        let auth_debug = format!("{resolved:?}");

        assert!(!cache_debug.contains("tok-1"));
        assert!(!cache_debug.contains("tenant-1"));
        assert!(!auth_debug.contains("tok-1"));
        assert!(!auth_debug.contains("tenant-1"));
        assert!(auth_debug.contains("authorization"));
        assert!(auth_debug.contains("x-tenant"));
    }

    #[test]
    fn build_request_headers_enforces_case_insensitive_precedence() {
        let mut extra_headers = BTreeMap::new();
        extra_headers.insert("X-Custom".into(), "from-extra".into());
        extra_headers.insert("Anthropic-Version".into(), "2099-01-01".into());
        extra_headers.insert("X-Api-Key".into(), "static-extra-key".into());
        extra_headers.insert("X-Static-Only".into(), "keep-me".into());
        let cfg = ProviderConfig {
            extra_headers,
            ..test_provider_config(ProviderWire::Anthropic)
        };

        let mut cred_headers = BTreeMap::new();
        cred_headers.insert("x-custom".into(), "from-cred".into());
        cred_headers.insert("anthropic-version".into(), "2024-01-01".into());
        cred_headers.insert("X-Tenant".into(), "acme".into());
        let cred = ResolvedCredential {
            token: Some("cred-tok".into()),
            headers: cred_headers,
            base_url: None,
            expires_at: None,
            wire_hints: ProviderWireHints::default(),
        };

        let built = build_request_headers(&cfg, Some((&cred, true))).unwrap();
        let map = header_map(&built);
        assert_eq!(map.get("x-custom").map(String::as_str), Some("from-cred"));
        assert_eq!(
            map.get("anthropic-version").map(String::as_str),
            Some("2024-01-01")
        );
        assert_eq!(map.get("x-tenant").map(String::as_str), Some("acme"));
        assert_eq!(map.get("x-api-key").map(String::as_str), Some("cred-tok"));
        assert_eq!(
            map.get("x-static-only").map(String::as_str),
            Some("keep-me")
        );

        let token_only = ResolvedCredential::from_token("tok-only");
        let built_extra_default = build_request_headers(&cfg, Some((&token_only, false))).unwrap();
        let map_extra_default = header_map(&built_extra_default);
        assert_eq!(
            map_extra_default.get("x-api-key").map(String::as_str),
            Some("tok-only")
        );
        assert_eq!(
            map_extra_default
                .get("anthropic-version")
                .map(String::as_str),
            Some("2099-01-01")
        );

        let mut auth_override_headers = BTreeMap::new();
        auth_override_headers.insert("Authorization".into(), "Bearer from-cred-header".into());
        auth_override_headers.insert("Anthropic-Version".into(), "2025-05-01".into());
        let cred_override = ResolvedCredential {
            token: Some("ignored-token".into()),
            headers: auth_override_headers,
            base_url: None,
            expires_at: None,
            wire_hints: ProviderWireHints::default(),
        };
        let built_override = build_request_headers(&cfg, Some((&cred_override, true))).unwrap();
        let map_override = header_map(&built_override);
        assert_eq!(
            map_override.get("authorization").map(String::as_str),
            Some("Bearer from-cred-header")
        );
        assert_eq!(map_override.get("x-api-key"), None);
        assert_eq!(
            map_override.get("anthropic-version").map(String::as_str),
            Some("2025-05-01")
        );

        let plain_cfg = test_provider_config(ProviderWire::Anthropic);
        let built_default = build_request_headers(&plain_cfg, Some((&token_only, false))).unwrap();
        let map_default = header_map(&built_default);
        assert_eq!(
            map_default.get("x-api-key").map(String::as_str),
            Some("tok-only")
        );
        assert_eq!(
            map_default.get("anthropic-version").map(String::as_str),
            Some("2023-06-01")
        );

        let built_none = build_request_headers(&cfg, None).unwrap();
        let map_none = header_map(&built_none);
        assert_eq!(
            map_none.get("x-api-key").map(String::as_str),
            Some("static-extra-key")
        );
        assert_eq!(
            map_none.get("anthropic-version").map(String::as_str),
            Some("2099-01-01")
        );
    }

    #[test]
    fn google_credential_suppresses_conflicting_static_auth_headers() {
        let mut key_extra = BTreeMap::new();
        key_extra.insert("X-Goog-Api-Key".into(), "stale-extra-key".into());
        key_extra.insert("X-Custom".into(), "keep-me".into());
        let key_cfg = ProviderConfig {
            extra_headers: key_extra,
            ..test_provider_config(ProviderWire::Google)
        };
        let cmd_token = ResolvedCredential::from_token("cmd-bearer");

        let bearer_headers = build_request_headers(&key_cfg, Some((&cmd_token, true))).unwrap();
        let bearer_map = header_map(&bearer_headers);
        assert_eq!(
            bearer_map.get("authorization").map(String::as_str),
            Some("Bearer cmd-bearer")
        );
        assert_eq!(bearer_map.get("x-goog-api-key"), None);
        assert_eq!(
            bearer_map.get("x-custom").map(String::as_str),
            Some("keep-me")
        );

        let mut bearer_extra = BTreeMap::new();
        bearer_extra.insert("Authorization".into(), "Bearer stale-extra".into());
        bearer_extra.insert("X-Custom".into(), "keep-me".into());
        let bearer_cfg = ProviderConfig {
            extra_headers: bearer_extra,
            ..test_provider_config(ProviderWire::Google)
        };
        let static_key = ResolvedCredential::from_token("fresh-api-key");

        let api_key_headers =
            build_request_headers(&bearer_cfg, Some((&static_key, false))).unwrap();
        let api_key_map = header_map(&api_key_headers);
        assert_eq!(
            api_key_map.get("x-goog-api-key").map(String::as_str),
            Some("fresh-api-key")
        );
        assert_eq!(api_key_map.get("authorization"), None);
        assert_eq!(
            api_key_map.get("x-custom").map(String::as_str),
            Some("keep-me")
        );
    }

    #[tokio::test]
    async fn empty_google_auth_command_uses_environment_api_key_header() {
        let mut extra_headers = BTreeMap::new();
        extra_headers.insert("Authorization".into(), "Bearer stale-extra".into());
        extra_headers.insert("X-Custom".into(), "keep-me".into());
        let cfg = ProviderConfig {
            auth_command: Some(vec!["true".into()]),
            extra_headers,
            ..test_provider_config(ProviderWire::Google)
        };
        let cache = CredentialCache::new();
        let resolved = cache
            .resolve_with(&cfg, SystemTime::now, |var| {
                (var == "GEMINI_API_KEY").then(|| "env-key".into())
            })
            .await
            .unwrap();

        assert!(!resolved.from_dynamic_auth);
        assert_eq!(resolved.headers["x-goog-api-key"], "env-key");
        assert_eq!(resolved.headers["x-custom"], "keep-me");
        assert!(!resolved.headers.contains_key(AUTHORIZATION));
    }

    #[tokio::test]
    async fn resolve_skips_static_fallback_for_extra_auth_headers_unless_auth_command_set() {
        let mut extra_headers = BTreeMap::new();
        extra_headers.insert("X-Api-Key".into(), "static-extra-key".into());
        let static_cfg = ProviderConfig {
            api_key: Some("ignored-static-key".into()),
            extra_headers,
            ..test_provider_config(ProviderWire::Anthropic)
        };
        let cache = CredentialCache::new();

        let static_resolved = cache.resolve(&static_cfg).await.unwrap();
        let static_map = header_map(&static_resolved.headers);
        assert!(!static_resolved.from_dynamic_auth);
        assert_eq!(static_resolved.generation, 0);
        assert_eq!(
            static_map.get("x-api-key").map(String::as_str),
            Some("static-extra-key")
        );
        assert_eq!(
            static_map.get("anthropic-version").map(String::as_str),
            Some("2023-06-01")
        );

        let dir = tempdir().unwrap();
        let counter = dir.path().join("count");
        let mut cmd_cfg = counter_config(&counter, None, None);
        cmd_cfg
            .extra_headers
            .insert("Authorization".into(), "Bearer stale-extra-token".into());
        let cmd_cache = CredentialCache::new();

        let cmd_resolved = cmd_cache.resolve(&cmd_cfg).await.unwrap();
        let cmd_map = header_map(&cmd_resolved.headers);
        assert!(cmd_resolved.from_dynamic_auth);
        assert_eq!(cmd_resolved.generation, 1);
        assert_eq!(
            cmd_map.get("authorization").map(String::as_str),
            Some("Bearer tok-1")
        );
        assert_eq!(
            cmd_map.get("x-tenant").map(String::as_str),
            Some("tenant-1")
        );
        assert_eq!(read_counter(&counter), 1);
    }

    #[tokio::test]
    async fn single_flight_deduplicates_concurrent_resolve_and_401_refresh() {
        let dir = tempdir().unwrap();
        let counter = dir.path().join("count");
        let cfg = counter_config(&counter, Some("0.05"), None);
        let cache = CredentialCache::new();

        let (a, b) = tokio::join!(cache.resolve(&cfg), cache.resolve(&cfg));
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(a.generation, 1);
        assert_eq!(b.generation, 1);
        assert_eq!(read_counter(&counter), 1);

        let (r1, r2) = tokio::join!(
            cache.refresh_after_unauthorized(&cfg, a.generation),
            cache.refresh_after_unauthorized(&cfg, b.generation)
        );
        let (r1, r2) = (r1.unwrap(), r2.unwrap());
        assert_eq!(r1.generation, 2);
        assert_eq!(r2.generation, 2);
        assert_eq!(
            header_map(&r1.headers)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer tok-2")
        );
        assert_eq!(
            header_map(&r2.headers)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer tok-2")
        );
        assert_eq!(read_counter(&counter), 2);
    }

    #[tokio::test]
    async fn invalid_auth_command_header_does_not_poison_cache() {
        let dir = tempdir().unwrap();
        let counter = dir.path().join("count");
        let mut cfg = counter_config(&counter, None, None);
        cfg.auth_command
            .as_mut()
            .expect("counter_config sets auth_command")
            .push("--bad-first-header".into());
        let cache = CredentialCache::new();

        let err = cache
            .resolve(&cfg)
            .await
            .expect_err("invalid header value must fail");
        assert!(matches!(err, ClientError::InvalidHeader { .. }));
        assert_eq!(read_counter(&counter), 1);

        let recovered = cache
            .resolve(&cfg)
            .await
            .expect("subsequent resolve should re-run auth_command and succeed");
        assert_eq!(recovered.generation, 1);
        assert_eq!(
            header_map(&recovered.headers)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer tok-2")
        );
        assert_eq!(
            header_map(&recovered.headers)
                .get("x-tenant")
                .map(String::as_str),
            Some("tenant-1")
        );
        assert_eq!(read_counter(&counter), 2);
    }

    #[tokio::test]
    async fn auth_plugin_registry_filters_capabilities_and_evicts_removed_clients() {
        let mut auth_manifest = PluginManifest::new("auth-a", "0.1.0");
        auth_manifest.capabilities = PluginCapabilities {
            provider_auth: true,
            ..PluginCapabilities::default()
        };
        let auth_client = Arc::new(
            ScriptedPlugin::new(auth_manifest)
                .connect()
                .await
                .expect("connect auth-a"),
        );

        let plain_client = Arc::new(
            ScriptedPlugin::new(PluginManifest::new("plain-b", "0.1.0"))
                .connect()
                .await
                .expect("connect plain-b"),
        );

        let registry = AuthPluginRegistry::new();

        registry.sync_from_clients(&[Arc::clone(&auth_client), plain_client]);
        assert_eq!(registry.names(), vec!["auth-a"]);
        assert!(registry.get("auth-a").is_some());
        assert!(registry.get("plain-b").is_none());

        registry.sync_from_clients(&[]);
        assert_eq!(registry.names(), Vec::<String>::new());
        assert!(registry.get("auth-a").is_none());
    }

    #[tokio::test]
    async fn auth_plugin_precedence_respects_api_key_auth_command_and_extra_headers() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_plugin = Arc::clone(&calls);
        let registry = connect_scripted_auth_plugin("precedence-auth", move |_| {
            calls_for_plugin.fetch_add(1, Ordering::SeqCst);
            ScriptedReply::Result(
                serde_json::to_value(AuthResolveResult {
                    token: Some("plugin-tok".into()),
                    ..AuthResolveResult::default()
                })
                .expect("serialize AuthResolveResult"),
            )
        })
        .await;

        let dir = tempdir().unwrap();
        let counter = dir.path().join("count");

        let mut extra_headers = BTreeMap::new();
        extra_headers.insert("Authorization".into(), "Bearer stale-extra".into());

        // api_key beats auth_plugin, auth_command, and extra_headers.
        let with_api_key = ProviderConfig {
            api_key: Some("static-key".into()),
            auth_plugin: Some("precedence-auth".into()),
            auth_command: counter_config(&counter, None, None).auth_command,
            extra_headers: extra_headers.clone(),
            ..test_provider_config(ProviderWire::OpenAi)
        };
        let cache = CredentialCache::with_auth(Some("primary".into()), Some(registry.clone()));
        let resolved_static = cache.resolve(&with_api_key).await.unwrap();
        assert!(!resolved_static.from_dynamic_auth);
        assert_eq!(
            header_map(&resolved_static.headers)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer static-key")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // auth_plugin beats auth_command and extra_headers when api_key is absent.
        let with_plugin = ProviderConfig {
            api_key: None,
            ..with_api_key
        };
        let resolved_plugin = cache.resolve(&with_plugin).await.unwrap();
        assert!(resolved_plugin.from_dynamic_auth);
        assert_eq!(
            header_map(&resolved_plugin.headers)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer plugin-tok")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            !counter.exists(),
            "auth_command must not run when auth_plugin resolves"
        );
    }

    #[tokio::test]
    async fn auth_plugin_error_paths_report_missing_empty_and_rpc_errors() {
        let empty_registry = AuthPluginRegistry::new();
        let cfg = ProviderConfig {
            auth_plugin: Some("missing-plugin".into()),
            ..test_provider_config(ProviderWire::OpenAi)
        };
        let missing_err = CredentialCache::with_auth(Some("p".into()), Some(empty_registry))
            .resolve(&cfg)
            .await
            .expect_err("unregistered plugin must fail");
        assert!(
            matches!(&missing_err, ClientError::Auth(msg) if msg.contains("missing-plugin")),
            "unexpected error: {missing_err:?}"
        );

        let empty_result_registry = connect_scripted_auth_plugin("empty-auth", |_| {
            ScriptedReply::Result(
                serde_json::to_value(AuthResolveResult::default())
                    .expect("serialize empty AuthResolveResult"),
            )
        })
        .await;
        let empty_cfg = ProviderConfig {
            auth_plugin: Some("empty-auth".into()),
            ..test_provider_config(ProviderWire::OpenAi)
        };
        let empty_err = CredentialCache::with_auth(Some("p".into()), Some(empty_result_registry))
            .resolve(&empty_cfg)
            .await
            .expect_err("empty token and headers must fail");
        assert!(
            matches!(&empty_err, ClientError::Auth(msg) if msg.contains("neither a token nor authentication headers")),
            "unexpected error: {empty_err:?}"
        );

        let rpc_registry = connect_scripted_auth_plugin("rpc-auth", |_| {
            ScriptedReply::Error(RpcError::new(-32000, "backend timeout"))
        })
        .await;
        let rpc_cfg = ProviderConfig {
            auth_plugin: Some("rpc-auth".into()),
            ..test_provider_config(ProviderWire::OpenAi)
        };
        let rpc_err = CredentialCache::with_auth(Some("p".into()), Some(rpc_registry))
            .resolve(&rpc_cfg)
            .await
            .expect_err("transient RPC error must fail");
        assert!(
            matches!(&rpc_err, ClientError::Auth(msg) if msg.contains("backend timeout")),
            "unexpected error: {rpc_err:?}"
        );
    }

    #[tokio::test]
    async fn auth_plugin_delegates_every_resolve_and_forwards_force_refresh_on_401() {
        let observed_force_refresh = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed_for_plugin = Arc::clone(&observed_force_refresh);
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_for_plugin = Arc::clone(&counter);
        let registry = connect_scripted_auth_plugin("direct-auth", move |params| {
            observed_for_plugin
                .lock()
                .expect("lock observed")
                .push(params.force_refresh);
            let n = counter_for_plugin.fetch_add(1, Ordering::SeqCst) + 1;
            ScriptedReply::Result(
                serde_json::to_value(AuthResolveResult {
                    token: Some(format!("tok-{n}")),
                    ..AuthResolveResult::default()
                })
                .expect("serialize AuthResolveResult"),
            )
        })
        .await;

        let cfg = ProviderConfig {
            auth_plugin: Some("direct-auth".into()),
            ..test_provider_config(ProviderWire::OpenAi)
        };
        let cache = CredentialCache::with_auth(Some("p".into()), Some(registry));

        let first = cache.resolve(&cfg).await.unwrap();
        assert!(first.from_dynamic_auth);
        assert_eq!(
            header_map(&first.headers)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer tok-1")
        );

        let second = cache.resolve(&cfg).await.unwrap();
        assert_eq!(
            header_map(&second.headers)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer tok-2")
        );

        let refreshed = cache
            .refresh_after_unauthorized(&cfg, second.generation)
            .await
            .unwrap();
        assert_eq!(
            header_map(&refreshed.headers)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer tok-3")
        );

        assert_eq!(counter.load(Ordering::SeqCst), 3);
        assert_eq!(
            *observed_force_refresh.lock().expect("lock observed"),
            vec![false, false, true]
        );
    }

    #[tokio::test]
    async fn auth_plugin_deduplicates_concurrent_401_force_refreshes() {
        let observed_force_refresh = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed_for_plugin = Arc::clone(&observed_force_refresh);
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_for_plugin = Arc::clone(&counter);
        let registry = connect_scripted_auth_plugin("dedup-auth", move |params| {
            observed_for_plugin
                .lock()
                .expect("lock observed")
                .push(params.force_refresh);
            let n = if params.force_refresh {
                counter_for_plugin.fetch_add(1, Ordering::SeqCst) + 1
            } else {
                counter_for_plugin.load(Ordering::SeqCst)
            };
            ScriptedReply::Result(
                serde_json::to_value(AuthResolveResult {
                    token: Some(format!("tok-{n}")),
                    ..AuthResolveResult::default()
                })
                .expect("serialize AuthResolveResult"),
            )
        })
        .await;

        let cfg = ProviderConfig {
            auth_plugin: Some("dedup-auth".into()),
            ..test_provider_config(ProviderWire::OpenAi)
        };
        let cache = CredentialCache::with_auth(Some("p".into()), Some(registry));

        let initial = cache.resolve(&cfg).await.expect("initial resolve");
        let (first_retry, second_retry) = tokio::join!(
            cache.refresh_after_unauthorized(&cfg, initial.generation),
            cache.refresh_after_unauthorized(&cfg, initial.generation),
        );
        let first_retry = first_retry.expect("first 401 refresh");
        let second_retry = second_retry.expect("second 401 refresh");

        assert_eq!(
            header_map(&first_retry.headers)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer tok-1")
        );
        assert_eq!(
            header_map(&second_retry.headers)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer tok-1")
        );

        let next_retry = cache
            .refresh_after_unauthorized(&cfg, first_retry.generation)
            .await
            .expect("subsequent 401 refresh");
        assert_eq!(
            header_map(&next_retry.headers)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer tok-2")
        );
        assert_eq!(
            *observed_force_refresh.lock().expect("lock observed"),
            vec![false, true, false, true]
        );
    }

    async fn connect_scripted_auth_plugin<F>(name: &str, on_resolve: F) -> AuthPluginRegistry
    where
        F: Fn(AuthResolveParams) -> ScriptedReply + Send + Sync + 'static,
    {
        let mut manifest = PluginManifest::new(name, "0.1.0");
        manifest.capabilities = PluginCapabilities {
            provider_auth: true,
            ..PluginCapabilities::default()
        };
        let client = Arc::new(
            ScriptedPlugin::new(manifest)
                .on_request(METHOD_AUTH_RESOLVE, move |raw| {
                    let params: AuthResolveParams =
                        serde_json::from_value(raw).expect("valid AuthResolveParams");
                    on_resolve(params)
                })
                .connect()
                .await
                .expect("connect scripted auth plugin"),
        );
        let registry = AuthPluginRegistry::new();
        registry.sync_from_clients(&[client]);
        registry
    }

    fn counter_config(
        counter_file: &Path,
        sleep_secs: Option<&str>,
        expires_at: Option<u64>,
    ) -> ProviderConfig {
        let mut cmd = vec![
            "sh".into(),
            fixture_script("auth_counter.sh")
                .to_string_lossy()
                .into_owned(),
            counter_file.to_string_lossy().into_owned(),
        ];
        if let Some(secs) = sleep_secs {
            cmd.push("--sleep".into());
            cmd.push(secs.into());
        }
        if let Some(exp) = expires_at {
            cmd.push("--expires-at".into());
            cmd.push(exp.to_string());
        }
        ProviderConfig {
            auth_command: Some(cmd),
            ..test_provider_config(ProviderWire::OpenAi)
        }
    }

    async fn resolve_at(
        cache: &CredentialCache,
        cfg: &ProviderConfig,
        clock_secs: &AtomicU64,
    ) -> Result<ResolvedRequestAuth, ClientError> {
        let now = UNIX_EPOCH + Duration::from_secs(clock_secs.load(Ordering::SeqCst));
        cache
            .resolve_with(cfg, || now, |var| std::env::var(var).ok())
            .await
    }

    fn header_map(headers: &HeaderMap) -> BTreeMap<String, String> {
        headers
            .iter()
            .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap().to_owned()))
            .collect()
    }
}
