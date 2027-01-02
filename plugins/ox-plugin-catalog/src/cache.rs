//! Atomic locked catalog cache storage, `ETag` / TTL management, and sync orchestration.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use jiff::Timestamp;
use ox_sys::fs::{
    acquire_private_lock, atomic_write, ensure_private_dir, lock_path_for, read_optional,
};
use serde::{Deserialize, Serialize};

use crate::config::{CatalogPluginConfig, ProviderSourceConfig, default_cache_dir};
use crate::discovery::{
    ProviderDiscoveryResult, discover_provider_models, enrich_catalog_with_discovered,
};
use crate::models_dev::{ModelsDevFetchResult, fetch_models_dev};
use crate::normalize::{NormalizedModel, apply_layer_toml, render_catalog_toml};

pub(crate) const CACHE_MODELS_FILENAME: &str = "models.toml";
pub(crate) const CACHE_META_FILENAME: &str = "meta.json";
const CACHE_SCHEMA_VERSION: u32 = 1;
const LOCK_TIMEOUT: Duration = Duration::from_secs(10);

/// Persisted metadata for the synced catalog cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CacheMeta {
    pub(crate) schema_version: u32,
    pub(crate) last_synced_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) etag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) models_dev_url: Option<String>,
    pub(crate) model_count: usize,
    pub(crate) sources: Vec<String>,
}

/// Result returned by [`sync_catalog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SyncOutcome {
    Fresh {
        cache_path: PathBuf,
        model_count: usize,
        last_synced_at: String,
    },
    NotModified {
        cache_path: PathBuf,
        model_count: usize,
        warnings: Vec<String>,
    },
    Updated {
        cache_path: PathBuf,
        model_count: usize,
        sources: Vec<String>,
        warnings: Vec<String>,
    },
}

pub(crate) fn models_cache_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join(CACHE_MODELS_FILENAME)
}

pub(crate) fn meta_cache_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join(CACHE_META_FILENAME)
}

/// Reads persisted cache metadata when present and valid.
pub(crate) fn read_cache_meta(cache_dir: &Path) -> Option<CacheMeta> {
    let raw = read_optional(&meta_cache_path(cache_dir)).ok()??;
    let meta: CacheMeta = serde_json::from_str(&raw).ok()?;
    (meta.schema_version == CACHE_SCHEMA_VERSION).then_some(meta)
}

/// Returns `true` when the cache is missing or older than `config.ttl_hours`.
pub(crate) fn is_cache_stale(
    cache_dir: &Path,
    config: &CatalogPluginConfig,
    now: Timestamp,
) -> bool {
    let meta = read_cache_meta(cache_dir);
    is_meta_stale(meta.as_ref(), &models_cache_path(cache_dir), config, now)
}

fn is_meta_stale(
    meta: Option<&CacheMeta>,
    models_path: &Path,
    config: &CatalogPluginConfig,
    now: Timestamp,
) -> bool {
    if !models_path.is_file() {
        return true;
    }
    let Some(meta) = meta else {
        return true;
    };
    let Ok(last_synced) = meta.last_synced_at.parse::<Timestamp>() else {
        return true;
    };
    let elapsed_secs = now.as_second().saturating_sub(last_synced.as_second());
    elapsed_secs < 0 || elapsed_secs >= config.ttl_seconds()
}

/// Builds a `reqwest::Client` honoring `config.request_timeout()`.
pub(crate) fn build_http_client(config: &CatalogPluginConfig) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(config.request_timeout())
        .user_agent(concat!("ox-plugin-catalog/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("failed to build HTTP client")
}

/// Synchronizes the model catalog into `cache_dir_override` or `$XDG_CACHE_HOME/ox/catalog`
/// using `ETag` and TTL checks.
pub(crate) async fn sync_catalog(
    config: &CatalogPluginConfig,
    client: &reqwest::Client,
    cache_dir_override: Option<&Path>,
    force: bool,
) -> Result<SyncOutcome> {
    let cache_dir = cache_dir_override
        .map(Path::to_path_buf)
        .or_else(default_cache_dir)
        .context("could not resolve catalog cache directory (XDG_CACHE_HOME / HOME unset)")?;
    sync_catalog_in_dir(config, client, &cache_dir, force, Timestamp::now()).await
}

pub(crate) async fn sync_catalog_in_dir(
    config: &CatalogPluginConfig,
    client: &reqwest::Client,
    cache_dir: &Path,
    force: bool,
    now: Timestamp,
) -> Result<SyncOutcome> {
    let models_path = models_cache_path(cache_dir);
    let existing_meta = read_cache_meta(cache_dir);

    if !force
        && let Some(meta) = &existing_meta
        && !is_meta_stale(Some(meta), &models_path, config, now)
    {
        return Ok(SyncOutcome::Fresh {
            cache_path: models_path,
            model_count: meta.model_count,
            last_synced_at: meta.last_synced_at.clone(),
        });
    }

    let enabled_sources =
        usize::from(config.sources.models_dev.enabled) + config.sources.providers.len();
    if enabled_sources == 0 {
        bail!("no catalog sources are enabled in ox-plugin-catalog configuration");
    }

    let mut models: BTreeMap<String, NormalizedModel> = BTreeMap::new();
    let mut warnings = Vec::new();
    let mut succeeded_sources = Vec::new();
    let mut models_dev_not_modified = false;
    let mut models_dev_failed = false;
    let mut next_etag: Option<String> = None;
    let mut models_dev_url_used: Option<String> = None;

    if config.sources.models_dev.enabled {
        let url = &config.sources.models_dev.url;
        let send_etag = (!force && models_path.is_file())
            .then(|| {
                existing_meta
                    .as_ref()
                    .filter(|meta| meta.models_dev_url.as_deref() == Some(url.as_str()))
                    .and_then(|meta| meta.etag.as_deref())
            })
            .flatten();

        match fetch_models_dev(client, url, send_etag).await {
            Ok(ModelsDevFetchResult::NotModified) => {
                models_dev_not_modified = true;
                next_etag = send_etag.map(str::to_owned);
                models_dev_url_used = Some(url.clone());
                succeeded_sources.push("models.dev".to_owned());
            }
            Ok(ModelsDevFetchResult::Updated {
                models: fetched,
                etag,
            }) => {
                models = fetched;
                next_etag = etag;
                models_dev_url_used = Some(url.clone());
                succeeded_sources.push("models.dev".to_owned());
            }
            Err(err) => {
                models_dev_failed = true;
                warnings.push(format!("models.dev sync failed: {err:#}"));
            }
        }
    }

    let seed_from_existing =
        (models_dev_not_modified || models_dev_failed) && !config.sources.providers.is_empty();
    if seed_from_existing && let Some(raw) = read_optional(&models_path)? {
        _ = apply_layer_toml(&mut models, &raw)?;
    }

    let providers_succeeded = sync_provider_sources(
        client,
        &config.sources.providers,
        &mut models,
        &mut succeeded_sources,
        &mut warnings,
    )
    .await;

    if succeeded_sources.is_empty() {
        bail!(
            "all enabled catalog sources failed: {}",
            warnings.join(" | ")
        );
    }

    let synced_at = now.to_string();
    if models_dev_not_modified && !providers_succeeded {
        return persist_not_modified_meta(
            cache_dir,
            synced_at,
            existing_meta,
            next_etag,
            models_dev_url_used,
            succeeded_sources,
            warnings,
        );
    }

    persist_updated_catalog(
        cache_dir,
        synced_at,
        &models,
        next_etag,
        models_dev_url_used,
        succeeded_sources,
        warnings,
    )
}

async fn sync_provider_sources(
    client: &reqwest::Client,
    providers: &[ProviderSourceConfig],
    models: &mut BTreeMap<String, NormalizedModel>,
    succeeded_sources: &mut Vec<String>,
    warnings: &mut Vec<String>,
) -> bool {
    let mut any_succeeded = false;
    for provider in providers {
        match discover_provider_models(client, provider).await {
            Ok(ProviderDiscoveryResult::Models(discovered)) => {
                enrich_catalog_with_discovered(models, discovered);
                succeeded_sources.push(format!("provider:{}", provider.name));
                any_succeeded = true;
            }
            Ok(ProviderDiscoveryResult::Skipped(warning)) => {
                warnings.push(warning);
            }
            Err(err) => {
                warnings.push(format!("provider `{}` failed: {err:#}", provider.name));
            }
        }
    }
    any_succeeded
}

fn persist_not_modified_meta(
    cache_dir: &Path,
    synced_at: String,
    existing_meta: Option<CacheMeta>,
    etag: Option<String>,
    models_dev_url: Option<String>,
    fallback_sources: Vec<String>,
    warnings: Vec<String>,
) -> Result<SyncOutcome> {
    ensure_private_dir(cache_dir)?;
    let models_path = models_cache_path(cache_dir);
    let lock_path = lock_path_for(&models_path);
    let _lock = acquire_private_lock(&lock_path, LOCK_TIMEOUT)
        .with_context(|| format!("failed to acquire catalog lock {}", lock_path.display()))?;

    let count = existing_meta.as_ref().map_or(0, |meta| meta.model_count);
    let updated_meta = CacheMeta {
        schema_version: CACHE_SCHEMA_VERSION,
        last_synced_at: synced_at,
        etag,
        models_dev_url,
        model_count: count,
        sources: existing_meta.map_or(fallback_sources, |meta| meta.sources),
    };
    let meta_json = serde_json::to_string_pretty(&updated_meta)?;
    atomic_write(&meta_cache_path(cache_dir), meta_json.as_bytes())?;

    Ok(SyncOutcome::NotModified {
        cache_path: models_path,
        model_count: count,
        warnings,
    })
}

fn persist_updated_catalog(
    cache_dir: &Path,
    synced_at: String,
    models: &BTreeMap<String, NormalizedModel>,
    etag: Option<String>,
    models_dev_url: Option<String>,
    sources: Vec<String>,
    warnings: Vec<String>,
) -> Result<SyncOutcome> {
    ensure_private_dir(cache_dir)?;
    let models_path = models_cache_path(cache_dir);
    let lock_path = lock_path_for(&models_path);
    let _lock = acquire_private_lock(&lock_path, LOCK_TIMEOUT)
        .with_context(|| format!("failed to acquire catalog lock {}", lock_path.display()))?;

    let rendered = render_catalog_toml(models, &synced_at)?;
    let meta = CacheMeta {
        schema_version: CACHE_SCHEMA_VERSION,
        last_synced_at: synced_at,
        etag,
        models_dev_url,
        model_count: models.len(),
        sources: sources.clone(),
    };
    let meta_json = serde_json::to_string_pretty(&meta)?;

    atomic_write(&models_path, rendered.as_bytes())?;
    atomic_write(&meta_cache_path(cache_dir), meta_json.as_bytes())?;

    Ok(SyncOutcome::Updated {
        cache_path: models_path,
        model_count: models.len(),
        sources,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::config::{ModelsDevSourceConfig, ProviderSourceConfig, SourcesConfig, WireKind};

    fn sample_models_dev_json() -> serde_json::Value {
        serde_json::json!({
            "openai": {
                "npm": "@ai-sdk/openai",
                "models": {
                    "acme-pro-1": {
                        "id": "acme-pro-1",
                        "name": "Acme Pro 1",
                        "reasoning": true,
                        "limit": { "context": 200_000, "output": 32_768 },
                        "cost": { "input": 2.0, "output": 8.0 }
                    }
                }
            }
        })
    }

    fn base_config(
        models_dev_url: String,
        providers: Vec<ProviderSourceConfig>,
    ) -> CatalogPluginConfig {
        CatalogPluginConfig {
            auto_sync: true,
            ttl_hours: 24,
            request_timeout_ms: 5_000,
            sources: SourcesConfig {
                models_dev: ModelsDevSourceConfig {
                    enabled: true,
                    url: models_dev_url,
                },
                providers,
            },
        }
    }

    #[tokio::test]
    async fn sync_respects_ttl_etag_304_and_force_bypass() {
        let server = MockServer::start().await;
        let dir = tempfile::TempDir::new().unwrap();
        let client = reqwest::Client::new();
        let config = base_config(format!("{}/api.json", server.uri()), Vec::new());

        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("etag", r#""v1""#)
                    .set_body_json(sample_models_dev_json()),
            )
            .expect(1)
            .mount(&server)
            .await;

        let t0: Timestamp = "2027-01-01T00:00:00Z".parse().unwrap();
        let first = sync_catalog_in_dir(&config, &client, dir.path(), false, t0)
            .await
            .unwrap();
        assert!(matches!(first, SyncOutcome::Updated { model_count: 1, .. }));
        assert!(models_cache_path(dir.path()).is_file());

        // Within TTL: 0 HTTP requests.
        let t1: Timestamp = "2027-01-01T12:00:00Z".parse().unwrap();
        let fresh = sync_catalog_in_dir(&config, &client, dir.path(), false, t1)
            .await
            .unwrap();
        assert!(matches!(fresh, SyncOutcome::Fresh { model_count: 1, .. }));

        // Stale: sends If-None-Match and handles 304.
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .and(header("if-none-match", r#""v1""#))
            .respond_with(ResponseTemplate::new(304))
            .expect(1)
            .mount(&server)
            .await;

        let t2: Timestamp = "2027-01-03T00:00:00Z".parse().unwrap();
        let not_mod = sync_catalog_in_dir(&config, &client, dir.path(), false, t2)
            .await
            .unwrap();
        assert!(matches!(
            not_mod,
            SyncOutcome::NotModified { model_count: 1, .. }
        ));
        assert_eq!(
            read_cache_meta(dir.path()).unwrap().last_synced_at,
            t2.to_string()
        );

        // --force bypasses TTL and omits If-None-Match.
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("etag", r#""v2""#)
                    .set_body_json(sample_models_dev_json()),
            )
            .expect(1)
            .mount(&server)
            .await;

        let forced = sync_catalog_in_dir(&config, &client, dir.path(), true, t2)
            .await
            .unwrap();
        assert!(matches!(
            forced,
            SyncOutcome::Updated { model_count: 1, .. }
        ));
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        assert!(!received[0].headers.contains_key("if-none-match"));
        assert_eq!(
            read_cache_meta(dir.path()).unwrap().etag.as_deref(),
            Some(r#""v2""#)
        );
    }

    #[tokio::test]
    async fn sync_handles_304_with_providers_and_partial_failure() {
        let server = MockServer::start().await;
        let dir = tempfile::TempDir::new().unwrap();
        let client = reqwest::Client::new();
        let provider = ProviderSourceConfig {
            name: "local-openai".to_owned(),
            wire: WireKind::OpenAi,
            base_url: Some(format!("{}/v1", server.uri())),
            api_key_env: None,
            api_key_file: None,
            extra_headers: BTreeMap::new(),
        };
        let config = base_config(format!("{}/api.json", server.uri()), vec![provider]);

        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("etag", r#""v1""#)
                    .set_body_json(sample_models_dev_json()),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "id": "local-extra-1" }]
            })))
            .mount(&server)
            .await;

        let t0: Timestamp = "2027-01-01T00:00:00Z".parse().unwrap();
        let initial = sync_catalog_in_dir(&config, &client, dir.path(), false, t0)
            .await
            .unwrap();
        assert!(matches!(
            initial,
            SyncOutcome::Updated { model_count: 2, .. }
        ));

        // 304 Not Modified with non-empty providers enriches over cached models.dev entries.
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .and(header("if-none-match", r#""v1""#))
            .respond_with(ResponseTemplate::new(304))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "id": "local-extra-2" }]
            })))
            .mount(&server)
            .await;

        let t1: Timestamp = "2027-01-03T00:00:00Z".parse().unwrap();
        let enriched = sync_catalog_in_dir(&config, &client, dir.path(), false, t1)
            .await
            .unwrap();
        assert!(matches!(
            enriched,
            SyncOutcome::Updated { model_count: 3, .. }
        ));
        assert_eq!(
            read_cache_meta(dir.path()).unwrap().etag.as_deref(),
            Some(r#""v1""#)
        );

        // Partial failure (models.dev 500, provider 200) preserves cached entries and clears ETag.
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "id": "local-extra-3" }]
            })))
            .mount(&server)
            .await;

        let t2: Timestamp = "2027-01-05T00:00:00Z".parse().unwrap();
        let partial = sync_catalog_in_dir(&config, &client, dir.path(), false, t2)
            .await
            .unwrap();
        assert!(matches!(
            partial,
            SyncOutcome::Updated { model_count: 4, .. }
        ));
        let partial_meta = read_cache_meta(dir.path()).unwrap();
        assert_eq!(partial_meta.etag, None);
        assert_eq!(partial_meta.models_dev_url, None);
    }

    #[tokio::test]
    async fn sync_preserves_cache_on_all_fail_and_ignores_stale_etag_on_url_change() {
        let server = MockServer::start().await;
        let dir = tempfile::TempDir::new().unwrap();
        let client = reqwest::Client::new();
        let config = base_config(format!("{}/api.json", server.uri()), Vec::new());

        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("etag", r#""v1""#)
                    .set_body_json(sample_models_dev_json()),
            )
            .mount(&server)
            .await;

        let t0: Timestamp = "2027-01-01T00:00:00Z".parse().unwrap();
        let initial = sync_catalog_in_dir(&config, &client, dir.path(), false, t0)
            .await
            .unwrap();
        assert!(matches!(
            initial,
            SyncOutcome::Updated { model_count: 1, .. }
        ));

        // All sources fail: returns Err and preserves existing cache on disk.
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let t1: Timestamp = "2027-01-03T00:00:00Z".parse().unwrap();
        assert!(
            sync_catalog_in_dir(&config, &client, dir.path(), false, t1)
                .await
                .is_err()
        );
        assert_eq!(read_cache_meta(dir.path()).unwrap().model_count, 1);

        // URL change omits stale If-None-Match even when an ETag was recorded for the old URL.
        let alt_config = base_config(format!("{}/api-v2.json", server.uri()), Vec::new());
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/api-v2.json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("etag", r#""new-v1""#)
                    .set_body_json(sample_models_dev_json()),
            )
            .expect(1)
            .mount(&server)
            .await;

        let t2: Timestamp = "2027-01-05T00:00:00Z".parse().unwrap();
        let migrated = sync_catalog_in_dir(&alt_config, &client, dir.path(), false, t2)
            .await
            .unwrap();
        assert!(matches!(
            migrated,
            SyncOutcome::Updated { model_count: 1, .. }
        ));
        let requests = server.received_requests().await.unwrap();
        assert!(!requests[0].headers.contains_key("if-none-match"));
    }
}
