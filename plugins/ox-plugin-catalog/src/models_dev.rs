//! Fetching and normalizing model metadata from `models.dev`.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, bail};
use ox_protocol::plugin::InputModality;
use reqwest::StatusCode;
use reqwest::header::{ETAG, IF_NONE_MATCH};
use serde::Deserialize;

use crate::config::WireKind;
use crate::normalize::{
    NormalizedModel, canonicalize_input_modalities, clamp_token_limits, normalize_pricing,
};

const FIRST_PARTY_PROVIDERS: &[&str] = &["anthropic", "google", "openai"];

/// Result of fetching the `models.dev` catalog endpoint.
#[derive(Debug)]
pub(crate) enum ModelsDevFetchResult {
    NotModified,
    Updated {
        models: BTreeMap<String, NormalizedModel>,
        etag: Option<String>,
    },
}

#[derive(Debug, Deserialize)]
struct RawProvider {
    npm: Option<String>,
    #[serde(default)]
    models: BTreeMap<String, RawModel>,
}

#[derive(Debug, Deserialize)]
struct RawModel {
    id: Option<String>,
    name: Option<String>,
    reasoning: Option<bool>,
    limit: Option<RawLimit>,
    cost: Option<RawCost>,
    modalities: Option<RawModalities>,
}

#[derive(Debug, Deserialize)]
struct RawLimit {
    context: Option<u64>,
    output: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RawCost {
    input: Option<f64>,
    output: Option<f64>,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct RawModalities {
    #[serde(default)]
    input: Vec<String>,
}

struct Candidate {
    is_first_party: bool,
    provider_id: String,
    model: NormalizedModel,
}

/// Fetches and normalizes models from `url`, sending `If-None-Match` when `etag` is provided.
pub(crate) async fn fetch_models_dev(
    client: &reqwest::Client,
    url: &str,
    etag: Option<&str>,
) -> Result<ModelsDevFetchResult> {
    let mut request = client.get(url);
    if let Some(etag) = etag.filter(|val| !val.trim().is_empty()) {
        request = request.header(IF_NONE_MATCH, etag);
    }
    let response = request
        .send()
        .await
        .with_context(|| format!("failed to fetch models.dev catalog from {url}"))?;

    if response.status() == StatusCode::NOT_MODIFIED {
        return Ok(ModelsDevFetchResult::NotModified);
    }
    if !response.status().is_success() {
        let status = response.status();
        bail!("models.dev request to {url} returned HTTP {status}");
    }

    let next_etag = response
        .headers()
        .get(ETAG)
        .and_then(|val| val.to_str().ok())
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_owned);
    let body = response
        .text()
        .await
        .with_context(|| format!("failed to read models.dev response body from {url}"))?;
    let models = parse_models_dev_json(&body)?;

    Ok(ModelsDevFetchResult::Updated {
        models,
        etag: next_etag,
    })
}

/// Parses and normalizes a `models.dev` JSON catalog payload.
pub(crate) fn parse_models_dev_json(body: &str) -> Result<BTreeMap<String, NormalizedModel>> {
    let providers: BTreeMap<String, RawProvider> =
        serde_json::from_str(body).context("failed to parse models.dev JSON payload")?;
    let mut candidates: BTreeMap<String, Candidate> = BTreeMap::new();

    for (provider_id, provider) in providers {
        let Some(wire) = map_provider_wire(provider.npm.as_deref(), &provider_id) else {
            continue;
        };
        let lower_provider = provider_id.to_ascii_lowercase();
        let is_first_party = FIRST_PARTY_PROVIDERS.contains(&lower_provider.as_str());

        for (map_key, raw) in provider.models {
            let raw_id = raw.id.as_deref().unwrap_or(&map_key).trim();
            if raw_id.is_empty() {
                continue;
            }
            let Some(limit) = raw.limit else {
                continue;
            };
            let Some((context_window, max_output_tokens)) =
                clamp_token_limits(limit.context.unwrap_or(0), limit.output.unwrap_or(0))
            else {
                continue;
            };

            let normalized_id = if is_first_party || raw_id.contains('/') {
                raw_id.to_owned()
            } else {
                format!("{lower_provider}/{raw_id}")
            };

            let name = raw
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let input_modalities = raw.modalities.as_ref().map_or_else(
                || vec![InputModality::Text],
                |m| canonicalize_input_modalities(&m.input),
            );
            let pricing = raw.cost.as_ref().and_then(|cost| {
                normalize_pricing(cost.input, cost.output, cost.cache_read, cost.cache_write)
            });

            let candidate = Candidate {
                is_first_party,
                provider_id: lower_provider.clone(),
                model: NormalizedModel {
                    id: normalized_id.clone(),
                    name,
                    wire,
                    context_window,
                    max_output_tokens,
                    supports_reasoning: raw.reasoning.unwrap_or(false),
                    supported_efforts: Vec::new(),
                    input_modalities,
                    max_attachment_bytes: None,
                    pricing,
                },
            };

            let should_replace = match candidates.get(&normalized_id) {
                None => true,
                Some(existing) => candidate_wins(&candidate, existing),
            };
            if should_replace {
                candidates.insert(normalized_id, candidate);
            }
        }
    }

    Ok(candidates
        .into_iter()
        .map(|(id, candidate)| (id, candidate.model))
        .collect())
}

fn map_provider_wire(npm: Option<&str>, provider_id: &str) -> Option<WireKind> {
    if let Some(pkg) = npm.map(str::to_ascii_lowercase) {
        if pkg.contains("anthropic") {
            return Some(WireKind::Anthropic);
        }
        if pkg.contains("google") {
            return Some(WireKind::Google);
        }
        if pkg.contains("openai") {
            return Some(WireKind::OpenAi);
        }
    }

    match provider_id.to_ascii_lowercase().as_str() {
        "anthropic" => Some(WireKind::Anthropic),
        "google" => Some(WireKind::Google),
        "openai" => Some(WireKind::OpenAi),
        _ => None,
    }
}

fn candidate_wins(new: &Candidate, existing: &Candidate) -> bool {
    match (new.is_first_party, existing.is_first_party) {
        (true, false) => true,
        (false, true) => false,
        _ => new.provider_id < existing.provider_id,
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

    #[test]
    fn parse_models_dev_maps_wires_prefixes_and_resolves_collisions() {
        let payload = indoc! {r#"
            {
                "aaa-gateway": {
                    "npm": "@ai-sdk/openai-compatible",
                    "models": {
                        "vendor/acme-shared": {
                            "id": "vendor/acme-shared",
                            "name": "Third Party Earlier",
                            "limit": { "context": 64000, "output": 8192 }
                        }
                    }
                },
                "openai": {
                    "npm": "@ai-sdk/openai",
                    "models": {
                        "acme-pro-1": {
                            "id": "acme-pro-1",
                            "name": "Acme Pro 1",
                            "reasoning": true,
                            "limit": { "context": 200000, "output": 32768 },
                            "cost": { "input": 2.5, "output": 10.0, "cache_read": 0.25 },
                            "modalities": { "input": ["image", "text", "pdf"] }
                        },
                        "vendor/acme-shared": {
                            "id": "vendor/acme-shared",
                            "name": "First Party Winner",
                            "limit": { "context": 128000, "output": 16384 }
                        },
                        "zero-limit": {
                            "id": "zero-limit",
                            "limit": { "context": 0, "output": 4096 }
                        }
                    }
                },
                "gateway-b": {
                    "npm": "@ai-sdk/openai-compatible",
                    "models": {
                        "shared/model": {
                            "id": "shared/model",
                            "name": "From B",
                            "limit": { "context": 64000, "output": 8192 }
                        },
                        "nova-mini-2": {
                            "id": "nova-mini-2",
                            "name": "Nova Mini 2",
                            "limit": { "context": 128000, "output": 16384 }
                        }
                    }
                },
                "gateway-a": {
                    "npm": "@ai-sdk/openai-compatible",
                    "models": {
                        "shared/model": {
                            "id": "shared/model",
                            "name": "From A",
                            "limit": { "context": 128000, "output": 16384 }
                        }
                    }
                },
                "unsupported-vendor": {
                    "npm": "@ai-sdk/cohere",
                    "models": {
                        "ignored-1": {
                            "id": "ignored-1",
                            "limit": { "context": 128000, "output": 4096 }
                        }
                    }
                }
            }
        "#};

        let models = parse_models_dev_json(payload).unwrap();
        assert_eq!(models.len(), 4);

        let pro = &models["acme-pro-1"];
        assert_eq!(pro.wire, WireKind::OpenAi);
        assert_eq!(pro.display_name(), "Acme Pro 1");
        assert!(pro.supports_reasoning);
        assert_eq!(pro.supported_efforts, Vec::<String>::new());
        assert_eq!(
            pro.input_modalities,
            vec![
                InputModality::Text,
                InputModality::Image,
                InputModality::Pdf,
            ]
        );
        let pricing = pro.pricing.unwrap();
        assert!((pricing.input - 2.5).abs() < f64::EPSILON);
        assert!((pricing.output - 10.0).abs() < f64::EPSILON);
        assert!((pricing.cache_read - 0.25).abs() < f64::EPSILON);

        // First-party beats earlier-alphabetical third-party provider on identical ID.
        assert_eq!(
            models["vendor/acme-shared"].display_name(),
            "First Party Winner"
        );
        assert!(models.contains_key("gateway-b/nova-mini-2"));
        assert_eq!(models["shared/model"].display_name(), "From A");
        assert!(!models.contains_key("zero-limit"));
        assert!(!models.contains_key("ignored-1"));
    }
}
