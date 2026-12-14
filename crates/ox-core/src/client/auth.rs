//! Provider credential caching, header merging, and single-flight refresh.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use reqwest::header::{HeaderName, HeaderValue};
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
    /// Per-request HTTP headers to attach (never shadowing `config.extra_headers`).
    pub headers: Vec<(HeaderName, HeaderValue)>,
    /// Whether the active credential came from `auth_command`.
    pub from_auth_command: bool,
    /// Cache generation observed when these headers were built.
    pub generation: u64,
}

impl fmt::Debug for ResolvedRequestAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let header_names: Vec<&str> = self.headers.iter().map(|(k, _)| k.as_str()).collect();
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

/// Builds per-request headers enforcing strict precedence:
/// `config.extra_headers` > `credential.headers` > `credential.token` > `spec.default_headers`.
///
/// Any header already present in `config.extra_headers` (case-insensitive) is omitted from the
/// returned list so it cannot override `reqwest::Client::default_headers`.
fn build_request_headers(
    config: &ProviderConfig,
    spec: WireAuthSpec,
    credential: Option<&ResolvedCredential>,
) -> Result<Vec<(HeaderName, HeaderValue)>, ClientError> {
    let mut headers = Vec::new();

    if let Some(cred) = credential {
        for (name, value) in &cred.headers {
            let parsed_name = header_name(name)?;
            let parsed_value = header_value(name, value)?;
            if !has_extra_header(config, name) {
                headers.push((parsed_name, parsed_value));
            }
        }

        let auth_already_supplied = has_existing_auth_header(config, spec.existing_auth_headers)
            || spec.existing_auth_headers.iter().any(|existing| {
                cred.headers
                    .keys()
                    .any(|key| key.eq_ignore_ascii_case(existing))
            });

        if !auth_already_supplied
            && let Some(token) = &cred.token
            && !has_extra_header(config, spec.token_header)
        {
            let raw = if spec.bearer {
                format!("Bearer {token}")
            } else {
                token.clone()
            };
            let parsed_name = header_name(spec.token_header)?;
            let parsed_value = header_value(spec.token_header, &raw)?;
            headers.push((parsed_name, parsed_value));
        }
    }

    for &(name, value) in spec.default_headers {
        if !has_extra_header(config, name) && !has_header_ci(&headers, name) {
            let parsed_name = header_name(name)?;
            let parsed_value = header_value(name, value)?;
            headers.push((parsed_name, parsed_value));
        }
    }

    Ok(headers)
}

fn has_existing_auth_header(config: &ProviderConfig, existing_auth_headers: &[&str]) -> bool {
    existing_auth_headers
        .iter()
        .any(|name| has_extra_header(config, name))
}

fn has_header_ci(headers: &[(HeaderName, HeaderValue)], name: &str) -> bool {
    headers
        .iter()
        .any(|(existing, _)| existing.as_str().eq_ignore_ascii_case(name))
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

    fn read_counter(path: &Path) -> usize {
        std::fs::read_to_string(path)
            .expect("counter file should exist")
            .lines()
            .count()
    }

    fn header_map(auth: &ResolvedRequestAuth) -> BTreeMap<String, String> {
        auth.headers
            .iter()
            .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap().to_owned()))
            .collect()
    }

    fn cache_with_clock(clock_secs: &Arc<AtomicU64>) -> CredentialCache {
        let clock = Arc::clone(clock_secs);
        let mut cache = CredentialCache::new();
        cache.now =
            Arc::new(move || UNIX_EPOCH + Duration::from_secs(clock.load(Ordering::SeqCst)));
        cache
    }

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
            header_map(&first).get("authorization").map(String::as_str),
            Some("Bearer tok-1")
        );

        clock.store(2_000_000_000, Ordering::SeqCst);
        let second = cache.resolve(&cfg, OPENAI_SPEC).await.unwrap();
        assert_eq!(second.generation, 1);
        assert_eq!(
            header_map(&second).get("authorization").map(String::as_str),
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
            header_map(&initial)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer tok-1")
        );
        assert_eq!(read_counter(&counter), 1);

        clock.store(exp - 61, Ordering::SeqCst);
        let still_fresh = cache.resolve(&cfg, OPENAI_SPEC).await.unwrap();
        assert_eq!(still_fresh.generation, 1);
        assert_eq!(
            header_map(&still_fresh)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer tok-1")
        );
        assert_eq!(read_counter(&counter), 1);

        clock.store(exp - 60, Ordering::SeqCst);
        let refreshed = cache.resolve(&cfg, OPENAI_SPEC).await.unwrap();
        assert_eq!(refreshed.generation, 2);
        assert_eq!(
            header_map(&refreshed)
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

        // Entries in extra_headers are omitted so reqwest's default_headers take effect.
        let built = build_request_headers(&cfg, ANTHROPIC_SPEC, Some(&cred)).unwrap();
        let map: BTreeMap<String, String> = built
            .iter()
            .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap().to_owned()))
            .collect();
        assert_eq!(map.get("x-custom"), None);
        assert_eq!(map.get("anthropic-version"), None);
        assert_eq!(map.get("x-tenant").map(String::as_str), Some("acme"));
        assert_eq!(map.get("x-api-key").map(String::as_str), Some("cred-tok"));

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
        let map_override: BTreeMap<String, String> = built_override
            .iter()
            .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap().to_owned()))
            .collect();
        assert_eq!(
            map_override.get("authorization").map(String::as_str),
            Some("Bearer from-cred-header")
        );
        assert_eq!(map_override.get("x-api-key"), None);
        assert_eq!(
            map_override.get("anthropic-version").map(String::as_str),
            Some("2025-05-01")
        );

        let token_only = ResolvedCredential {
            token: Some("tok-only".into()),
            headers: BTreeMap::new(),
            expires_at: None,
        };
        let built_default =
            build_request_headers(&plain_cfg, ANTHROPIC_SPEC, Some(&token_only)).unwrap();
        let map_default: BTreeMap<String, String> = built_default
            .iter()
            .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap().to_owned()))
            .collect();
        assert_eq!(
            map_default.get("x-api-key").map(String::as_str),
            Some("tok-only")
        );
        assert_eq!(
            map_default.get("anthropic-version").map(String::as_str),
            Some("2023-06-01")
        );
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
            header_map(&r1).get("authorization").map(String::as_str),
            Some("Bearer tok-2")
        );
        assert_eq!(
            header_map(&r2).get("authorization").map(String::as_str),
            Some("Bearer tok-2")
        );
        assert_eq!(read_counter(&counter), 2);
    }

    #[tokio::test]
    async fn invalid_auth_command_header_does_not_poison_cache() {
        let dir = tempdir().unwrap();
        let counter = dir.path().join("count");
        let cfg = ProviderConfig {
            auth_command: Some(vec![
                "sh".into(),
                "-c".into(),
                r#"printf 'x\n' >>"$1"; count=$(wc -l <"$1" | tr -d '[:space:]'); if [ "$count" -eq 1 ]; then printf '%s\n' '{"token":"tok-1","headers":{"X-Bad":"line1\r\nline2"}}'; else printf '%s\n' '{"token":"tok-2","headers":{"X-Good":"ok"}}'; fi"#.into(),
                "auth-script".into(),
                counter.to_string_lossy().into_owned(),
            ]),
            ..test_provider_config(ProviderWire::OpenAi)
        };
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
            header_map(&recovered)
                .get("authorization")
                .map(String::as_str),
            Some("Bearer tok-2")
        );
        assert_eq!(
            header_map(&recovered).get("x-good").map(String::as_str),
            Some("ok")
        );
        assert_eq!(read_counter(&counter), 2);
    }
}
