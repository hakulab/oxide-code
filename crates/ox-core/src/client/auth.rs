//! Provider credential caching, header merging, and single-flight refresh.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use reqwest::header::{HeaderMap, HeaderName};
use tokio::sync::Mutex;

use super::{ClientError, has_extra_header, header_name, header_value};
use crate::config::{ProviderConfig, ResolvedCredential};

/// Margin before `expires_at` at which cached credentials are proactively refreshed.
pub(crate) const EARLY_REFRESH_WINDOW: Duration = Duration::from_secs(60);

/// Wire-specific authentication and default header specification.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WireAuthSpec {
    /// Header names (ASCII lowercase) that satisfy authentication when already present.
    pub existing_auth_headers: &'static [&'static str],
    /// Fallback environment variable name for static API keys.
    pub env_var: &'static str,
    /// Header name used to send a resolved `token`.
    pub token_header: &'static str,
    /// Whether `token` is formatted as `Bearer <token>`.
    pub bearer: bool,
    /// Wire-level default headers (lowest precedence).
    pub default_headers: &'static [(&'static str, &'static str)],
}

/// Resolved per-request headers and provenance metadata.
#[derive(Clone)]
pub(crate) struct ResolvedRequestAuth {
    /// Per-request HTTP headers to attach, overriding matching `config.extra_headers`.
    pub headers: HeaderMap,
    /// Whether the active credential came from `auth_command`.
    pub from_auth_command: bool,
    /// Cache generation observed when these headers were built.
    pub generation: u64,
}

impl fmt::Debug for ResolvedRequestAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let header_names: Vec<&str> = self.headers.keys().map(HeaderName::as_str).collect();
        f.debug_struct("ResolvedRequestAuth")
            .field("headers", &header_names)
            .field("from_auth_command", &self.from_auth_command)
            .field("generation", &self.generation)
            .finish()
    }
}

/// Per-wire credential cache with TTL early-refresh and single-flight HTTP 401 refresh.
#[derive(Clone)]
pub(crate) struct CredentialCache {
    state: Arc<Mutex<CacheState>>,
    #[cfg(test)]
    pub(crate) now: Arc<dyn Fn() -> SystemTime + Send + Sync>,
}

#[derive(Default)]
struct CacheState {
    entry: Option<CachedCredential>,
    generation: u64,
}

#[derive(Clone)]
struct CachedCredential {
    credential: ResolvedCredential,
    from_auth_command: bool,
}

impl Default for CredentialCache {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for CredentialCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CredentialCache").finish_non_exhaustive()
    }
}

impl CredentialCache {
    /// Creates an empty credential cache using the system clock.
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(CacheState::default())),
            #[cfg(test)]
            now: Arc::new(SystemTime::now),
        }
    }

    /// Resolves request headers for `config` and `spec`, reusing a fresh cached `auth_command`
    /// credential when available.
    pub(crate) async fn resolve(
        &self,
        config: &ProviderConfig,
        spec: WireAuthSpec,
    ) -> Result<ResolvedRequestAuth, ClientError> {
        if config.auth_command.is_none()
            && has_existing_auth_header(config, spec.existing_auth_headers)
        {
            let headers = build_request_headers(config, spec, None)?;
            return Ok(ResolvedRequestAuth {
                headers,
                from_auth_command: false,
                generation: 0,
            });
        }

        let mut guard = self.state.lock().await;
        let now = self.current_time();
        if let Some(cached) = &guard.entry
            && cached.credential.is_fresh_at(now, EARLY_REFRESH_WINDOW)
        {
            let from_auth_command = cached.from_auth_command;
            let generation = guard.generation;
            let credential = cached.credential.clone();
            drop(guard);
            let headers = build_request_headers(config, spec, Some(&credential))?;
            return Ok(ResolvedRequestAuth {
                headers,
                from_auth_command,
                generation,
            });
        }

        self.refresh_locked(&mut guard, config, spec).await
    }

    /// Refreshes credentials after an HTTP 401 response using single-flight deduplication keyed by
    /// `failed_generation`.
    pub(crate) async fn refresh_after_unauthorized(
        &self,
        config: &ProviderConfig,
        spec: WireAuthSpec,
        failed_generation: u64,
    ) -> Result<ResolvedRequestAuth, ClientError> {
        let mut guard = self.state.lock().await;
        let now = self.current_time();
        if guard.generation != failed_generation
            && let Some(cached) = &guard.entry
            && cached.credential.is_fresh_at(now, EARLY_REFRESH_WINDOW)
        {
            let from_auth_command = cached.from_auth_command;
            let generation = guard.generation;
            let credential = cached.credential.clone();
            drop(guard);
            let headers = build_request_headers(config, spec, Some(&credential))?;
            return Ok(ResolvedRequestAuth {
                headers,
                from_auth_command,
                generation,
            });
        }

        guard.entry = None;
        self.refresh_locked(&mut guard, config, spec).await
    }

    async fn refresh_locked(
        &self,
        guard: &mut CacheState,
        config: &ProviderConfig,
        spec: WireAuthSpec,
    ) -> Result<ResolvedRequestAuth, ClientError> {
        let resolved = resolve_with_env_fallback(config, spec.env_var).await?;
        if let Some((credential, from_auth_command)) = resolved {
            let headers = build_request_headers(config, spec, Some(&credential))?;
            guard.generation = guard.generation.wrapping_add(1);
            let generation = guard.generation;
            guard.entry = from_auth_command.then_some(CachedCredential {
                credential,
                from_auth_command,
            });
            Ok(ResolvedRequestAuth {
                headers,
                from_auth_command,
                generation,
            })
        } else {
            let headers = build_request_headers(config, spec, None)?;
            guard.entry = None;
            Ok(ResolvedRequestAuth {
                headers,
                from_auth_command: false,
                generation: guard.generation,
            })
        }
    }

    #[cfg(test)]
    fn current_time(&self) -> SystemTime {
        (self.now)()
    }

    #[cfg(not(test))]
    #[expect(
        clippy::unused_self,
        reason = "method signature matches the test clock implementation"
    )]
    fn current_time(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Builds per-request headers in unified precedence order:
/// `credential.headers` > `credential.token` > `config.extra_headers` > `spec.default_headers`.
///
/// Static `config.extra_headers` are attached via `reqwest::Client::default_headers`, which only
/// fills headers absent from the per-request [`HeaderMap`]. Any header present in the returned map
/// therefore replaces a matching `extra_headers` entry case-insensitively. When
/// `config.auth_command` is absent and `config.extra_headers` already supplies an authentication
/// header, [`CredentialCache::resolve`] skips static / env credential resolution and passes
/// `credential = None`.
fn build_request_headers(
    config: &ProviderConfig,
    spec: WireAuthSpec,
    credential: Option<&ResolvedCredential>,
) -> Result<HeaderMap, ClientError> {
    let mut headers = HeaderMap::new();

    for &(name, value) in spec.default_headers {
        if !has_extra_header(config, name) {
            headers.insert(header_name(name)?, header_value(name, value)?);
        }
    }

    if let Some(cred) = credential {
        let cred_supplies_auth = spec.existing_auth_headers.iter().any(|existing| {
            cred.headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case(existing))
        });

        if !cred_supplies_auth && let Some(token) = &cred.token {
            let raw = if spec.bearer {
                format!("Bearer {token}")
            } else {
                token.clone()
            };
            headers.insert(
                header_name(spec.token_header)?,
                header_value(spec.token_header, &raw)?,
            );
        }

        for (name, value) in &cred.headers {
            headers.insert(header_name(name)?, header_value(name, value)?);
        }
    }

    Ok(headers)
}

fn has_existing_auth_header(config: &ProviderConfig, existing_auth_headers: &[&str]) -> bool {
    existing_auth_headers
        .iter()
        .any(|name| has_extra_header(config, name))
}

pub(crate) async fn resolve_with_env_fallback(
    config: &ProviderConfig,
    env_var: &str,
) -> Result<Option<(ResolvedCredential, bool)>, ClientError> {
    if let Some(resolved) = config.resolve_credential_with_source().await? {
        return Ok(Some(resolved));
    }

    if let Ok(env_key) = std::env::var(env_var) {
        let trimmed = env_key.trim();
        if !trimmed.is_empty() {
            return Ok(Some((
                ResolvedCredential {
                    token: Some(trimmed.to_owned()),
                    headers: BTreeMap::new(),
                    expires_at: None,
                },
                false,
            )));
        }
    }

    Ok(None)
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
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::UNIX_EPOCH;

    use tempfile::tempdir;

    use super::*;
    use crate::config::ProviderWire;
    use crate::test_support::{fixture_script, test_provider_config};

    const ANTHROPIC_SPEC: WireAuthSpec = WireAuthSpec {
        existing_auth_headers: &["authorization", "x-api-key"],
        env_var: "OX_TEST_NONEXISTENT_ANTHROPIC_KEY",
        token_header: "x-api-key",
        bearer: false,
        default_headers: &[("anthropic-version", "2023-06-01")],
    };

    const OPENAI_SPEC: WireAuthSpec = WireAuthSpec {
        existing_auth_headers: &["authorization"],
        env_var: "OX_TEST_NONEXISTENT_OPENAI_KEY",
        token_header: "authorization",
        bearer: true,
        default_headers: &[],
    };

    #[tokio::test]
    async fn cache_reuses_credential_for_lifetime_when_expires_at_omitted() {
        let dir = tempdir().unwrap();
        let counter = dir.path().join("count");
        let cfg = counter_config(&counter, None, None);
        let clock = Arc::new(AtomicU64::new(1_700_000_000));
        let cache = cache_with_clock(&clock);

        let first = cache.resolve(&cfg, OPENAI_SPEC).await.unwrap();
        assert!(first.from_auth_command);
        assert_eq!(first.generation, 1);
        assert_eq!(
            header_map(&first.headers)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer tok-1")
        );

        clock.store(2_000_000_000, Ordering::SeqCst);
        let second = cache.resolve(&cfg, OPENAI_SPEC).await.unwrap();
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
        let cache = cache_with_clock(&clock);

        let initial = cache.resolve(&cfg, OPENAI_SPEC).await.unwrap();
        assert_eq!(
            header_map(&initial.headers)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer tok-1")
        );
        assert_eq!(read_counter(&counter), 1);

        clock.store(exp - 61, Ordering::SeqCst);
        let still_fresh = cache.resolve(&cfg, OPENAI_SPEC).await.unwrap();
        assert_eq!(still_fresh.generation, 1);
        assert_eq!(
            header_map(&still_fresh.headers)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer tok-1")
        );
        assert_eq!(read_counter(&counter), 1);

        clock.store(exp - 60, Ordering::SeqCst);
        let refreshed = cache.resolve(&cfg, OPENAI_SPEC).await.unwrap();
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

        let resolved = cache.resolve(&cfg, OPENAI_SPEC).await.unwrap();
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
            expires_at: None,
        };

        let built = build_request_headers(&cfg, ANTHROPIC_SPEC, Some(&cred)).unwrap();
        let map = header_map(&built);
        assert_eq!(map.get("x-custom").map(String::as_str), Some("from-cred"));
        assert_eq!(
            map.get("anthropic-version").map(String::as_str),
            Some("2024-01-01")
        );
        assert_eq!(map.get("x-tenant").map(String::as_str), Some("acme"));
        assert_eq!(map.get("x-api-key").map(String::as_str), Some("cred-tok"));
        assert_eq!(map.get("x-static-only"), None);

        let token_only = ResolvedCredential {
            token: Some("tok-only".into()),
            headers: BTreeMap::new(),
            expires_at: None,
        };
        let built_extra_default =
            build_request_headers(&cfg, ANTHROPIC_SPEC, Some(&token_only)).unwrap();
        let map_extra_default = header_map(&built_extra_default);
        assert_eq!(
            map_extra_default.get("x-api-key").map(String::as_str),
            Some("tok-only")
        );
        assert_eq!(map_extra_default.get("anthropic-version"), None);

        let plain_cfg = test_provider_config(ProviderWire::Anthropic);
        let mut auth_override_headers = BTreeMap::new();
        auth_override_headers.insert("Authorization".into(), "Bearer from-cred-header".into());
        auth_override_headers.insert("Anthropic-Version".into(), "2025-05-01".into());
        let cred_override = ResolvedCredential {
            token: Some("ignored-token".into()),
            headers: auth_override_headers,
            expires_at: None,
        };
        let built_override =
            build_request_headers(&plain_cfg, ANTHROPIC_SPEC, Some(&cred_override)).unwrap();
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

        let built_default =
            build_request_headers(&plain_cfg, ANTHROPIC_SPEC, Some(&token_only)).unwrap();
        let map_default = header_map(&built_default);
        assert_eq!(
            map_default.get("x-api-key").map(String::as_str),
            Some("tok-only")
        );
        assert_eq!(
            map_default.get("anthropic-version").map(String::as_str),
            Some("2023-06-01")
        );

        let built_none = build_request_headers(&cfg, ANTHROPIC_SPEC, None).unwrap();
        let map_none = header_map(&built_none);
        assert_eq!(map_none.get("x-api-key"), None);
        assert_eq!(map_none.get("anthropic-version"), None);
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

        let static_resolved = cache.resolve(&static_cfg, ANTHROPIC_SPEC).await.unwrap();
        let static_map = header_map(&static_resolved.headers);
        assert!(!static_resolved.from_auth_command);
        assert_eq!(static_resolved.generation, 0);
        assert_eq!(static_map.get("x-api-key"), None);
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

        let cmd_resolved = cmd_cache.resolve(&cmd_cfg, OPENAI_SPEC).await.unwrap();
        let cmd_map = header_map(&cmd_resolved.headers);
        assert!(cmd_resolved.from_auth_command);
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

        let (a, b) = tokio::join!(
            cache.resolve(&cfg, OPENAI_SPEC),
            cache.resolve(&cfg, OPENAI_SPEC)
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(a.generation, 1);
        assert_eq!(b.generation, 1);
        assert_eq!(read_counter(&counter), 1);

        let (r1, r2) = tokio::join!(
            cache.refresh_after_unauthorized(&cfg, OPENAI_SPEC, a.generation),
            cache.refresh_after_unauthorized(&cfg, OPENAI_SPEC, b.generation)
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
            .resolve(&cfg, OPENAI_SPEC)
            .await
            .expect_err("invalid header value must fail");
        assert!(matches!(err, ClientError::InvalidHeader { .. }));
        assert_eq!(read_counter(&counter), 1);

        let recovered = cache
            .resolve(&cfg, OPENAI_SPEC)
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

    fn cache_with_clock(clock_secs: &Arc<AtomicU64>) -> CredentialCache {
        let clock = Arc::clone(clock_secs);
        let mut cache = CredentialCache::new();
        cache.now =
            Arc::new(move || UNIX_EPOCH + Duration::from_secs(clock.load(Ordering::SeqCst)));
        cache
    }

    fn header_map(headers: &HeaderMap) -> BTreeMap<String, String> {
        headers
            .iter()
            .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap().to_owned()))
            .collect()
    }
}
