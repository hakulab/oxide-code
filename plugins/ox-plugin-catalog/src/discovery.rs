//! Optional provider `/v1/models` endpoint discovery and catalog enrichment.

use std::collections::BTreeMap;
use std::fs;

use anyhow::{Context as _, Result, bail};
use reqwest::header::{AUTHORIZATION, HeaderName, HeaderValue};
use serde::Deserialize;

use crate::config::{ProviderSourceConfig, WireKind};
use crate::normalize::{NormalizedModel, clamp_token_limits, lookup_model};

const MAX_DISCOVERY_PAGES: usize = 10;
const FALLBACK_CONTEXT_WINDOW: u32 = 128_000;
const FALLBACK_MAX_OUTPUT_TOKENS: u32 = 16_384;
const ANTHROPIC_API_VERSION: &str = "2023-06-01";

/// Minimal model descriptor returned by a provider's `/models` endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiscoveredModel {
    pub(crate) id: String,
    pub(crate) name: Option<String>,
    pub(crate) wire: WireKind,
    pub(crate) context_window: Option<u32>,
    pub(crate) max_output_tokens: Option<u32>,
}

/// Outcome of probing a single configured provider discovery source.
#[derive(Debug)]
pub(crate) enum ProviderDiscoveryResult {
    Models(Vec<DiscoveredModel>),
    Skipped(String),
}

#[derive(Debug, Deserialize)]
struct OpenAiModelsResponse {
    #[serde(default)]
    data: Vec<OpenAiModelItem>,
}

#[derive(Debug, Deserialize)]
struct OpenAiModelItem {
    id: String,
}

#[derive(Debug, Deserialize)]
struct AnthropicModelsResponse {
    #[serde(default)]
    data: Vec<AnthropicModelItem>,
    #[serde(default)]
    has_more: bool,
    last_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AnthropicModelItem {
    id: String,
    display_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GoogleModelsResponse {
    #[serde(default)]
    models: Vec<GoogleModelItem>,
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GoogleModelItem {
    name: String,
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    #[serde(rename = "inputTokenLimit")]
    input_token_limit: Option<u64>,
    #[serde(rename = "outputTokenLimit")]
    output_token_limit: Option<u64>,
}

/// Probes a configured provider's model listing endpoint using process environment variables.
pub(crate) async fn discover_provider_models(
    client: &reqwest::Client,
    source: &ProviderSourceConfig,
) -> Result<ProviderDiscoveryResult> {
    discover_provider_models_with_env(client, source, |key| std::env::var(key).ok()).await
}

/// Probes a configured provider's model listing endpoint with an explicit environment lookup.
pub(crate) async fn discover_provider_models_with_env(
    client: &reqwest::Client,
    source: &ProviderSourceConfig,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<ProviderDiscoveryResult> {
    let api_key = resolve_api_key(source, &env_lookup)?;
    let allow_unauthenticated = source.wire == WireKind::OpenAi && source.base_url.is_some();
    if api_key.is_none() && !allow_unauthenticated {
        let env_name = source
            .api_key_env
            .as_deref()
            .unwrap_or_else(|| source.wire.default_api_key_env());
        return Ok(ProviderDiscoveryResult::Skipped(format!(
            "skipped provider `{}`: no API key found (set `{env_name}` or `api_key_file`)",
            source.name
        )));
    }

    let base_url = source
        .base_url
        .as_deref()
        .unwrap_or_else(|| source.wire.default_base_url())
        .trim_end_matches('/');

    let models = match source.wire {
        WireKind::OpenAi => discover_openai(client, base_url, api_key.as_deref(), source).await?,
        WireKind::Anthropic => {
            discover_anthropic(client, base_url, api_key.as_deref(), source).await?
        }
        WireKind::Google => discover_google(client, base_url, api_key.as_deref(), source).await?,
    };
    Ok(ProviderDiscoveryResult::Models(models))
}

/// Merges discovered provider models into `catalog` without clobbering richer metadata.
pub(crate) fn enrich_catalog_with_discovered(
    catalog: &mut BTreeMap<String, NormalizedModel>,
    discovered: Vec<DiscoveredModel>,
) {
    for item in discovered {
        if item.id.trim().is_empty() {
            continue;
        }
        if let Some(existing) = catalog.get_mut(&item.id) {
            if existing.name.is_none() && item.name.is_some() {
                existing.name = item.name;
            }
            continue;
        }
        if lookup_model(catalog, &item.id).is_some() {
            continue;
        }
        let context_window = item.context_window.unwrap_or(FALLBACK_CONTEXT_WINDOW);
        let max_output_tokens = item
            .max_output_tokens
            .unwrap_or(FALLBACK_MAX_OUTPUT_TOKENS)
            .min(context_window);
        catalog.insert(
            item.id.clone(),
            NormalizedModel {
                id: item.id,
                name: item.name,
                wire: item.wire,
                context_window,
                max_output_tokens,
                supports_reasoning: false,
                supported_efforts: Vec::new(),
                // Omit modalities so built-in capabilities are preserved when overlaying.
                input_modalities: Vec::new(),
                max_attachment_bytes: None,
                pricing: None,
            },
        );
    }
}

fn resolve_api_key(
    source: &ProviderSourceConfig,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> Result<Option<String>> {
    if let Some(path) = &source.api_key_file {
        let raw = fs::read_to_string(path).with_context(|| {
            format!(
                "failed to read api_key_file {} for provider `{}`",
                path.display(),
                source.name
            )
        })?;
        let trimmed = raw.trim();
        return Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()));
    }

    if let Some(env_var) = source.api_key_env.as_deref() {
        return Ok(env_lookup(env_var)
            .as_deref()
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(str::to_owned));
    }

    if source.base_url.is_none() {
        return Ok(env_lookup(source.wire.default_api_key_env())
            .as_deref()
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(str::to_owned));
    }

    Ok(None)
}

fn apply_extra_headers(
    mut builder: reqwest::RequestBuilder,
    source: &ProviderSourceConfig,
) -> Result<reqwest::RequestBuilder> {
    for (name, value) in &source.extra_headers {
        let header_name = HeaderName::from_bytes(name.as_bytes()).with_context(|| {
            format!(
                "invalid extra header name `{name}` for provider `{}`",
                source.name
            )
        })?;
        let header_value = HeaderValue::from_str(value).with_context(|| {
            format!(
                "invalid extra header value for `{name}` on provider `{}`",
                source.name
            )
        })?;
        builder = builder.header(header_name, header_value);
    }
    Ok(builder)
}

async fn discover_openai(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
    source: &ProviderSourceConfig,
) -> Result<Vec<DiscoveredModel>> {
    let url = format!("{base_url}/models");
    let mut req = client.get(&url);
    if let Some(key) = api_key {
        req = req.header(AUTHORIZATION, format!("Bearer {key}"));
    }
    req = apply_extra_headers(req, source)?;

    let resp = req
        .send()
        .await
        .with_context(|| format!("failed to query OpenAI models at {url}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        bail!("OpenAI models endpoint {url} returned HTTP {status}");
    }
    let body: OpenAiModelsResponse = resp
        .json()
        .await
        .with_context(|| format!("failed to parse OpenAI models response from {url}"))?;

    Ok(body
        .data
        .into_iter()
        .filter_map(|item| {
            let id = item.id.trim().to_owned();
            (!id.is_empty()).then_some(DiscoveredModel {
                id,
                name: None,
                wire: WireKind::OpenAi,
                context_window: None,
                max_output_tokens: None,
            })
        })
        .collect())
}

async fn discover_anthropic(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
    source: &ProviderSourceConfig,
) -> Result<Vec<DiscoveredModel>> {
    let url = format!("{base_url}/models");
    let mut after_id: Option<String> = None;
    let mut collected = Vec::new();

    for _ in 0..MAX_DISCOVERY_PAGES {
        let mut request_url = reqwest::Url::parse(&url)
            .with_context(|| format!("invalid Anthropic models URL {url}"))?;
        if let Some(cursor) = after_id.as_deref() {
            request_url
                .query_pairs_mut()
                .append_pair("after_id", cursor);
        }
        let mut req = client
            .get(request_url)
            .header("anthropic-version", ANTHROPIC_API_VERSION);
        if let Some(key) = api_key {
            req = req.header("x-api-key", key);
        }
        req = apply_extra_headers(req, source)?;

        let resp = req
            .send()
            .await
            .with_context(|| format!("failed to query Anthropic models at {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            bail!("Anthropic models endpoint {url} returned HTTP {status}");
        }
        let body: AnthropicModelsResponse = resp
            .json()
            .await
            .with_context(|| format!("failed to parse Anthropic models response from {url}"))?;

        for item in body.data {
            let id = item.id.trim().to_owned();
            if id.is_empty() {
                continue;
            }
            let name = item
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            collected.push(DiscoveredModel {
                id,
                name,
                wire: WireKind::Anthropic,
                context_window: None,
                max_output_tokens: None,
            });
        }

        if !body.has_more {
            break;
        }
        let Some(next) = body.last_id.filter(|s| !s.is_empty()) else {
            break;
        };
        after_id = Some(next);
    }

    Ok(collected)
}

async fn discover_google(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
    source: &ProviderSourceConfig,
) -> Result<Vec<DiscoveredModel>> {
    let url = format!("{base_url}/models");
    let mut page_token: Option<String> = None;
    let mut collected = Vec::new();

    for _ in 0..MAX_DISCOVERY_PAGES {
        let mut request_url = reqwest::Url::parse(&url)
            .with_context(|| format!("invalid Google models URL {url}"))?;
        if let Some(token) = page_token.as_deref() {
            request_url
                .query_pairs_mut()
                .append_pair("pageToken", token);
        }
        let mut req = client.get(request_url);
        if let Some(key) = api_key {
            req = req.header("x-goog-api-key", key);
        }
        req = apply_extra_headers(req, source)?;

        let resp = req
            .send()
            .await
            .with_context(|| format!("failed to query Google models at {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            bail!("Google models endpoint {url} returned HTTP {status}");
        }
        let body: GoogleModelsResponse = resp
            .json()
            .await
            .with_context(|| format!("failed to parse Google models response from {url}"))?;

        for item in body.models {
            let id = item
                .name
                .trim()
                .strip_prefix("models/")
                .unwrap_or(item.name.trim())
                .to_owned();
            if id.is_empty() {
                continue;
            }
            let name = item
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let (context_window, max_output_tokens) = item
                .input_token_limit
                .zip(item.output_token_limit)
                .and_then(|(ctx, out)| clamp_token_limits(ctx, out))
                .unzip();
            collected.push(DiscoveredModel {
                id,
                name,
                wire: WireKind::Google,
                context_window,
                max_output_tokens,
            });
        }

        let Some(next) = body.next_page_token.filter(|s| !s.is_empty()) else {
            break;
        };
        page_token = Some(next);
    }

    Ok(collected)
}

#[cfg(test)]
mod tests {
    use ox_protocol::plugin::InputModality;
    use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::normalize::PricingEntry;

    #[tokio::test]
    async fn discover_openai_allows_unauthenticated_custom_base_url_without_leaking_default_key() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("x-custom", "yes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "id": "local-llama-8b" }]
            })))
            .mount(&server)
            .await;

        let source = ProviderSourceConfig {
            name: "local-openai".to_owned(),
            wire: WireKind::OpenAi,
            base_url: Some(format!("{}/v1", server.uri())),
            api_key_env: None,
            api_key_file: None,
            extra_headers: BTreeMap::from([("X-Custom".to_owned(), "yes".to_owned())]),
        };
        let client = reqwest::Client::new();
        let ProviderDiscoveryResult::Models(models) =
            discover_provider_models_with_env(&client, &source, |key| {
                (key == "OPENAI_API_KEY").then(|| "host-secret-must-not-leak".to_owned())
            })
            .await
            .unwrap()
        else {
            panic!("expected models");
        };
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "local-llama-8b");

        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        assert!(!received[0].headers.contains_key("authorization"));
    }

    #[tokio::test]
    async fn discover_skips_when_explicit_api_key_env_is_unset_without_falling_back() {
        let source = ProviderSourceConfig {
            name: "custom-anthropic".to_owned(),
            wire: WireKind::Anthropic,
            base_url: None,
            api_key_env: Some("CUSTOM_ANTHROPIC_KEY".to_owned()),
            api_key_file: None,
            extra_headers: BTreeMap::new(),
        };
        let client = reqwest::Client::new();
        let result = discover_provider_models_with_env(&client, &source, |key| {
            (key == "ANTHROPIC_API_KEY").then(|| "default-key-must-not-be-used".to_owned())
        })
        .await
        .unwrap();
        assert!(matches!(result, ProviderDiscoveryResult::Skipped(_)));
    }

    #[tokio::test]
    async fn discover_anthropic_paginates_and_reads_api_key_file() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("x-api-key", "secret-key"))
            .and(query_param_is_missing("after_id"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "id": "acme-pro-1", "display_name": "Acme Pro 1" }],
                "has_more": true,
                "last_id": "acme-pro-1"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("x-api-key", "secret-key"))
            .and(query_param("after_id", "acme-pro-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "id": "acme-mini-2", "display_name": "Acme Mini 2" }],
                "has_more": false
            })))
            .mount(&server)
            .await;

        let dir = tempfile::TempDir::new().unwrap();
        let key_file = dir.path().join("key");
        fs::write(&key_file, "secret-key\n").unwrap();

        let source = ProviderSourceConfig {
            name: "acme".to_owned(),
            wire: WireKind::Anthropic,
            base_url: Some(format!("{}/v1", server.uri())),
            api_key_env: None,
            api_key_file: Some(key_file),
            extra_headers: BTreeMap::new(),
        };
        let client = reqwest::Client::new();
        let ProviderDiscoveryResult::Models(models) =
            discover_provider_models_with_env(&client, &source, |_| None)
                .await
                .unwrap()
        else {
            panic!("expected models");
        };
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "acme-pro-1");
        assert_eq!(models[1].id, "acme-mini-2");
    }

    #[tokio::test]
    async fn discover_google_strips_models_prefix_and_paginates() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1beta/models"))
            .and(header("x-goog-api-key", "g-key"))
            .and(query_param_is_missing("pageToken"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": [{
                    "name": "models/orion-flash-1",
                    "displayName": "Orion Flash 1",
                    "inputTokenLimit": 1_048_576,
                    "outputTokenLimit": 65_536
                }],
                "nextPageToken": "tok-2"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1beta/models"))
            .and(header("x-goog-api-key", "g-key"))
            .and(query_param("pageToken", "tok-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": [{
                    "name": "models/orion-pro-2",
                    "displayName": "Orion Pro 2",
                    "inputTokenLimit": 2_000_000,
                    "outputTokenLimit": 65_536
                }]
            })))
            .mount(&server)
            .await;

        let dir = tempfile::TempDir::new().unwrap();
        let key_file = dir.path().join("google-key");
        fs::write(&key_file, "g-key").unwrap();

        let source = ProviderSourceConfig {
            name: "orion".to_owned(),
            wire: WireKind::Google,
            base_url: Some(format!("{}/v1beta", server.uri())),
            api_key_env: None,
            api_key_file: Some(key_file),
            extra_headers: BTreeMap::new(),
        };
        let client = reqwest::Client::new();
        let ProviderDiscoveryResult::Models(models) =
            discover_provider_models_with_env(&client, &source, |_| None)
                .await
                .unwrap()
        else {
            panic!("expected models");
        };
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "orion-flash-1");
        assert_eq!(models[0].context_window, Some(1_048_576));
        assert_eq!(models[1].id, "orion-pro-2");
    }

    #[test]
    fn enrich_catalog_preserves_richer_models_dev_metadata() {
        let mut catalog = BTreeMap::from([(
            "acme-pro-1".to_owned(),
            NormalizedModel {
                id: "acme-pro-1".to_owned(),
                name: Some("Acme Pro Rich".to_owned()),
                wire: WireKind::Anthropic,
                context_window: 200_000,
                max_output_tokens: 32_768,
                supports_reasoning: true,
                supported_efforts: Vec::new(),
                input_modalities: vec![InputModality::Text, InputModality::Image],
                max_attachment_bytes: None,
                pricing: Some(PricingEntry {
                    input: 3.0,
                    output: 15.0,
                    cache_read: 0.0,
                    cache_write: 0.0,
                }),
            },
        )]);

        enrich_catalog_with_discovered(
            &mut catalog,
            vec![
                DiscoveredModel {
                    id: "acme-pro-1".to_owned(),
                    name: Some("Overwritten Name".to_owned()),
                    wire: WireKind::Anthropic,
                    context_window: Some(10_000),
                    max_output_tokens: Some(1_000),
                },
                DiscoveredModel {
                    id: "acme-new-2".to_owned(),
                    name: Some("Acme New 2".to_owned()),
                    wire: WireKind::Anthropic,
                    context_window: Some(64_000),
                    max_output_tokens: Some(8_192),
                },
            ],
        );

        assert_eq!(catalog["acme-pro-1"].display_name(), "Acme Pro Rich");
        assert_eq!(catalog["acme-pro-1"].context_window, 200_000);
        assert!(catalog["acme-pro-1"].pricing.is_some());
        assert_eq!(catalog["acme-new-2"].context_window, 64_000);
        assert_eq!(catalog["acme-new-2"].input_modalities, Vec::new());
    }
}
