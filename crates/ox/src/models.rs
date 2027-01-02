//! CLI subcommands for inspecting and syncing the local model catalog (`ox models`).

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr as _;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use clap::{Args, Subcommand};
use jiff::Timestamp;
use ox_core::catalog::{CatalogModel, InputModality, ModelCatalog, ModelPricing};
use ox_core::client::ReasoningEffort;
use ox_core::config::ProviderWire;
use ox_core::trust::TrustDecision;
use ox_sys::fs::{atomic_write, read_optional};
use reqwest::StatusCode;
use reqwest::header::{ETAG, IF_NONE_MATCH};
use serde::{Deserialize, Serialize};

use crate::runtime::{
    cache_catalog_path, load_model_catalog, resolve_default_config_path,
    user_catalog_path_from_config,
};
use crate::workspace::resolve_workspace_trust;

const DEFAULT_MODELS_DEV_URL: &str = "https://models.dev/api.json";
const MODELS_DEV_URL_ENV: &str = "OX_MODELS_DEV_URL";
const META_FILENAME: &str = "meta.json";
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const BUILTIN_PROVIDERS: [(&str, ProviderWire); 3] = [
    ("anthropic", ProviderWire::Anthropic),
    ("openai", ProviderWire::OpenAi),
    ("google", ProviderWire::Google),
];

/// Flags for `ox models`.
#[derive(Debug, Args)]
pub(crate) struct ModelsArgs {
    /// Path to a TOML configuration file (populated from the top-level `--config` flag).
    #[arg(skip)]
    pub(crate) config: Option<PathBuf>,
    /// Model catalog subcommand action.
    #[command(subcommand)]
    pub(crate) action: ModelsCommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum ModelsCommand {
    /// Sync the local model catalog cache from `models.dev`.
    Sync {
        /// Ignore the cached `ETag` and re-download the full catalog.
        #[arg(long)]
        force: bool,
        /// Write the generated catalog to an explicit path instead of the cache directory.
        #[arg(long, hide = true)]
        output: Option<PathBuf>,
        /// Merge a curated overlay TOML into the generated catalog.
        #[arg(long, hide = true)]
        overrides: Option<PathBuf>,
        /// Fail if the existing output file differs from freshly generated output.
        #[arg(long, hide = true)]
        check: bool,
    },
    /// List models from the merged catalog.
    List {
        /// Optional case-insensitive filter matched against model ID, name, or provider.
        filter: Option<String>,
    },
    /// Show resolved metadata for a single model.
    Info {
        /// Wire model identifier to inspect.
        id: String,
    },
}

pub(crate) async fn run_models_command<W: Write>(args: ModelsArgs, mut out: W) -> Result<()> {
    match args.action {
        ModelsCommand::Sync {
            force,
            output,
            overrides,
            check,
        } => {
            let (dest_path, write_meta) = match output {
                Some(path) => (path, false),
                None => (
                    cache_catalog_path()
                        .context("could not resolve cache directory for model catalog")?,
                    true,
                ),
            };
            let options = SyncOptions {
                url: resolve_models_dev_url(),
                dest_path,
                overrides_path: overrides,
                force,
                check,
                write_meta,
            };
            run_models_sync(&options, &mut out).await
        }
        ModelsCommand::List { filter } => {
            let catalog = load_cli_catalog(args.config.as_deref())?;
            write_models_list(&catalog, filter.as_deref(), &mut out)
        }
        ModelsCommand::Info { id } => {
            let catalog = load_cli_catalog(args.config.as_deref())?;
            write_model_info(&catalog, &id, &mut out)
        }
    }
}

struct SyncOptions {
    url: String,
    dest_path: PathBuf,
    overrides_path: Option<PathBuf>,
    force: bool,
    check: bool,
    write_meta: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SyncMeta {
    #[serde(skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
    synced_at: String,
}

#[derive(Debug, Serialize)]
struct SerializedCatalog {
    models: Vec<CatalogModel>,
}

enum FetchPayload {
    NotModified,
    Updated { body: String, etag: Option<String> },
}

async fn run_models_sync<W: Write>(options: &SyncOptions, out: &mut W) -> Result<()> {
    let meta_path = options.dest_path.with_file_name(META_FILENAME);
    let use_etag = options.write_meta && !options.force && !options.check;
    let existing_etag = if use_etag && options.dest_path.is_file() {
        read_optional(&meta_path)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<SyncMeta>(&raw).ok())
            .and_then(|meta| meta.etag)
    } else {
        None
    };

    let FetchPayload::Updated {
        body,
        etag: next_etag,
    } = fetch_models_dev_payload(&options.url, existing_etag.as_deref()).await?
    else {
        writeln!(
            out,
            "Model catalog is already up to date ({}).",
            options.dest_path.display()
        )?;
        return Ok(());
    };

    let mut models = parse_models_dev_json(&body)?;
    if let Some(overrides_path) = options.overrides_path.as_deref() {
        models = apply_overrides(models, overrides_path)?;
    }

    let count = models.len();
    let toml_body = toml::to_string_pretty(&SerializedCatalog { models })
        .context("failed to serialize synced model catalog to TOML")?;
    let content = format!("# Generated by ox models sync. Do not edit manually.\n\n{toml_body}");

    if options.check {
        let existing = read_optional(&options.dest_path).with_context(|| {
            format!(
                "failed to read existing model catalog {}",
                options.dest_path.display()
            )
        })?;
        let expected =
            ModelCatalog::from_toml(&content).context("failed to parse generated model catalog")?;
        let matches = existing
            .as_deref()
            .and_then(|raw| ModelCatalog::from_toml(raw).ok())
            .is_some_and(|parsed| parsed == expected);
        if !matches {
            bail!(
                "{} is out of date. Run `ox models sync` to refresh it",
                options.dest_path.display()
            );
        }
        writeln!(
            out,
            "{} is up to date ({count} models).",
            options.dest_path.display()
        )?;
        return Ok(());
    }

    atomic_write(&options.dest_path, content.as_bytes()).with_context(|| {
        format!(
            "failed to write model catalog cache {}",
            options.dest_path.display()
        )
    })?;

    if options.write_meta {
        let meta = SyncMeta {
            etag: next_etag,
            synced_at: Timestamp::now().to_string(),
        };
        let meta_json = serde_json::to_string_pretty(&meta)
            .context("failed to serialize model catalog metadata")?;
        atomic_write(&meta_path, meta_json.as_bytes()).with_context(|| {
            format!(
                "failed to write model catalog metadata {}",
                meta_path.display()
            )
        })?;
    }

    writeln!(
        out,
        "Synced {count} models to {}.",
        options.dest_path.display()
    )?;
    Ok(())
}

async fn fetch_models_dev_payload(url: &str, existing_etag: Option<&str>) -> Result<FetchPayload> {
    let client = reqwest::Client::builder()
        .user_agent(concat!("ox/", env!("CARGO_PKG_VERSION")))
        .timeout(HTTP_TIMEOUT)
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .build()
        .context("failed to build HTTP client")?;

    let mut request = client.get(url);
    if let Some(etag) = existing_etag.filter(|val| !val.trim().is_empty()) {
        request = request.header(IF_NONE_MATCH, etag);
    }

    let response = request
        .send()
        .await
        .with_context(|| format!("failed to fetch model catalog from {url}"))?;

    if response.status() == StatusCode::NOT_MODIFIED {
        return Ok(FetchPayload::NotModified);
    }
    if !response.status().is_success() {
        let status = response.status();
        bail!("model catalog request to {url} returned HTTP {status}");
    }

    let etag = response
        .headers()
        .get(ETAG)
        .and_then(|val| val.to_str().ok())
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_owned);
    let body = response
        .text()
        .await
        .with_context(|| format!("failed to read model catalog response from {url}"))?;

    Ok(FetchPayload::Updated { body, etag })
}

fn resolve_models_dev_url() -> String {
    std::env::var(MODELS_DEV_URL_ENV)
        .ok()
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())
        .unwrap_or_else(|| DEFAULT_MODELS_DEV_URL.to_owned())
}

fn apply_overrides(models: Vec<CatalogModel>, overrides_path: &Path) -> Result<Vec<CatalogModel>> {
    let overrides_raw = std::fs::read_to_string(overrides_path).with_context(|| {
        format!(
            "failed to read catalog overrides {}",
            overrides_path.display()
        )
    })?;
    let overrides = ModelCatalog::from_toml(&overrides_raw).with_context(|| {
        format!(
            "failed to parse catalog overrides {}",
            overrides_path.display()
        )
    })?;
    let mut by_id: BTreeMap<String, CatalogModel> = models
        .into_iter()
        .map(|model| (model.id.clone(), model))
        .collect();
    for model in overrides.models() {
        by_id.insert(model.id.clone(), model.clone());
    }
    Ok(by_id.into_values().collect())
}

#[derive(Debug, Deserialize)]
struct RawProvider {
    #[serde(default)]
    models: BTreeMap<String, RawModel>,
}

#[derive(Debug, Deserialize)]
struct RawModel {
    id: Option<String>,
    #[serde(rename = "type")]
    model_type: Option<String>,
    name: Option<String>,
    reasoning: Option<bool>,
    #[serde(default)]
    reasoning_options: Vec<RawReasoningOption>,
    limit: Option<RawLimit>,
    cost: Option<RawCost>,
    modalities: Option<RawModalities>,
}

#[derive(Debug, Deserialize)]
struct RawReasoningOption {
    #[serde(rename = "type")]
    option_type: Option<String>,
    #[serde(default)]
    values: Vec<String>,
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
    output: Option<Vec<String>>,
}

fn parse_models_dev_json(body: &str) -> Result<Vec<CatalogModel>> {
    let providers: BTreeMap<String, RawProvider> =
        serde_json::from_str(body).context("failed to parse models.dev JSON payload")?;
    let mut by_id: BTreeMap<String, CatalogModel> = BTreeMap::new();
    let mut counts_by_provider: BTreeMap<&str, usize> = BTreeMap::new();

    for (provider_id, provider) in providers {
        let Some((canonical_provider, wire)) = builtin_wire_for_provider(&provider_id) else {
            continue;
        };

        for (map_key, raw) in provider.models {
            if raw
                .model_type
                .as_deref()
                .is_some_and(|kind| !kind.eq_ignore_ascii_case("chat"))
            {
                continue;
            }
            if let Some(outputs) = raw
                .modalities
                .as_ref()
                .and_then(|modalities| modalities.output.as_deref())
                && !outputs
                    .iter()
                    .any(|m| m.trim().eq_ignore_ascii_case("text"))
            {
                continue;
            }

            let id = raw.id.as_deref().unwrap_or(&map_key).trim();
            if id.is_empty() {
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

            let supports_reasoning = raw.reasoning.unwrap_or(false);
            let supported_efforts = if supports_reasoning {
                extract_supported_efforts(&raw.reasoning_options)
            } else {
                Vec::new()
            };
            let input_modalities = normalize_input_modalities(raw.modalities.as_ref());
            let pricing = raw.cost.as_ref().and_then(normalize_pricing);
            let name = raw
                .name
                .as_deref()
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_owned);

            *counts_by_provider.entry(canonical_provider).or_insert(0) += 1;
            by_id.insert(
                id.to_owned(),
                CatalogModel {
                    id: id.to_owned(),
                    name,
                    wire,
                    context_window,
                    max_output_tokens,
                    supports_reasoning,
                    supported_efforts,
                    input_modalities,
                    max_attachment_bytes: None,
                    pricing,
                },
            );
        }
    }

    let missing_providers: Vec<&str> = BUILTIN_PROVIDERS
        .iter()
        .map(|(name, _)| *name)
        .filter(|name| counts_by_provider.get(name).copied().unwrap_or(0) == 0)
        .collect();
    if !missing_providers.is_empty() {
        bail!(
            "models.dev payload yielded no models for built-in provider(s): {}",
            missing_providers.join(", ")
        );
    }

    Ok(by_id.into_values().collect())
}

fn builtin_wire_for_provider(provider: &str) -> Option<(&'static str, ProviderWire)> {
    BUILTIN_PROVIDERS
        .iter()
        .copied()
        .find(|(name, _)| *name == provider)
}

fn clamp_token_limits(context: u64, output: u64) -> Option<(u32, u32)> {
    if context == 0 || output == 0 {
        return None;
    }
    let context_u32 = u32::try_from(context).unwrap_or(u32::MAX);
    let output_u32 = u32::try_from(output).unwrap_or(u32::MAX).min(context_u32);
    Some((context_u32, output_u32))
}

fn extract_supported_efforts(options: &[RawReasoningOption]) -> Vec<ReasoningEffort> {
    let mut efforts = Vec::new();
    for opt in options {
        if !opt
            .option_type
            .as_deref()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("effort"))
        {
            continue;
        }
        for raw in &opt.values {
            let lower = raw.trim().to_ascii_lowercase();
            let parsed = if lower == "none" {
                Some(ReasoningEffort::Off)
            } else {
                ReasoningEffort::from_str(&lower).ok()
            };
            if let Some(effort) = parsed {
                efforts.push(effort);
            }
        }
    }
    efforts.sort_unstable();
    efforts.dedup();
    efforts
}

fn normalize_input_modalities(modalities: Option<&RawModalities>) -> Vec<InputModality> {
    let raw_inputs = modalities.map_or(&[][..], |m| m.input.as_slice());
    let has = |target: &str| {
        raw_inputs
            .iter()
            .any(|m| m.trim().eq_ignore_ascii_case(target))
    };
    let mut result = vec![InputModality::Text];
    if has("image") {
        result.push(InputModality::Image);
    }
    if has("pdf") {
        result.push(InputModality::Pdf);
    }
    if has("audio") {
        result.push(InputModality::Audio);
    }
    if has("video") {
        result.push(InputModality::Video);
    }
    result
}

fn normalize_pricing(cost: &RawCost) -> Option<ModelPricing> {
    let input = valid_rate(cost.input?)?;
    let output = valid_rate(cost.output?)?;
    let cache_read = cost.cache_read.and_then(valid_rate).unwrap_or(0.0);
    let cache_write = cost.cache_write.and_then(valid_rate).unwrap_or(0.0);
    Some(ModelPricing {
        input,
        output,
        cache_read,
        cache_write,
    })
}

fn valid_rate(value: f64) -> Option<f64> {
    (value.is_finite() && value >= 0.0).then_some(if value == 0.0 { 0.0 } else { value })
}

fn load_cli_catalog(config_path: Option<&Path>) -> Result<ModelCatalog> {
    let default_config = resolve_default_config_path();
    let effective_config = config_path.or(default_config.as_deref());
    let user_path = user_catalog_path_from_config(effective_config);
    let cwd = std::env::current_dir().ok();
    let project_root = cwd
        .as_deref()
        .filter(|dir| resolve_workspace_trust(dir, false) == TrustDecision::Allowed);
    load_model_catalog(user_path.as_deref(), project_root).map(|(catalog, _)| catalog)
}

fn write_models_list<W: Write>(
    catalog: &ModelCatalog,
    filter: Option<&str>,
    out: &mut W,
) -> Result<()> {
    let filter_lower = filter.map(str::to_ascii_lowercase);
    let models: Vec<&CatalogModel> = catalog
        .models()
        .filter(|model| {
            filter_lower.as_deref().is_none_or(|needle| {
                model.id.to_ascii_lowercase().contains(needle)
                    || model.display_name().to_ascii_lowercase().contains(needle)
                    || model.wire.as_str().to_ascii_lowercase().contains(needle)
            })
        })
        .collect();

    if models.is_empty() {
        match filter {
            Some(pattern) => writeln!(out, "No models matching `{pattern}`.")?,
            None => writeln!(out, "No models found.")?,
        }
        return Ok(());
    }

    let id_width = models
        .iter()
        .map(|m| m.id.len())
        .max()
        .unwrap_or(2)
        .max("ID".len());
    let wire_width = models
        .iter()
        .map(|m| m.wire.as_str().len())
        .max()
        .unwrap_or(8)
        .max("PROVIDER".len());

    writeln!(
        out,
        "{:<id_width$}  {:<wire_width$}  {:>9}  {:>7}  {:<9}  PRICING (IN/OUT)",
        "ID", "PROVIDER", "CONTEXT", "MAX OUT", "REASONING"
    )?;
    for model in models {
        let context = format_tokens(model.context_window);
        let max_out = format_tokens(model.max_output_tokens);
        let reasoning = if model.supports_reasoning {
            "yes"
        } else {
            "no"
        };
        let pricing = model.pricing.map_or_else(
            || "-".to_owned(),
            |p| format!("${} / ${}", format_rate(p.input), format_rate(p.output)),
        );
        writeln!(
            out,
            "{:<id_width$}  {:<wire_width$}  {:>9}  {:>7}  {:<9}  {pricing}",
            model.id,
            model.wire.as_str(),
            context,
            max_out,
            reasoning
        )?;
    }
    Ok(())
}

fn write_model_info<W: Write>(catalog: &ModelCatalog, id: &str, out: &mut W) -> Result<()> {
    let Some(model) = catalog.get(id) else {
        bail!("model `{id}` not found in catalog. Run `ox models sync` to refresh the cache");
    };

    writeln!(out, "ID: {}", model.id)?;
    writeln!(out, "Name: {}", model.display_name())?;
    writeln!(out, "Provider: {}", model.wire.as_str())?;
    writeln!(out, "Context window: {} tokens", model.context_window)?;
    writeln!(out, "Max output tokens: {} tokens", model.max_output_tokens)?;
    writeln!(
        out,
        "Reasoning: {}",
        if model.supports_reasoning {
            "yes"
        } else {
            "no"
        }
    )?;
    if model.supports_reasoning {
        let efforts: Vec<String> = model
            .effective_supported_efforts()
            .into_iter()
            .map(|effort| effort.to_string())
            .collect();
        writeln!(out, "Supported efforts: {}", efforts.join(", "))?;
    }
    let modalities: Vec<&str> = model
        .input_modalities
        .iter()
        .map(|m| match m {
            InputModality::Text => "text",
            InputModality::Image => "image",
            InputModality::Pdf => "pdf",
            InputModality::Audio => "audio",
            InputModality::Video => "video",
        })
        .collect();
    writeln!(out, "Input modalities: {}", modalities.join(", "))?;
    if let Some(bytes) = model.max_attachment_bytes {
        writeln!(out, "Max attachment bytes: {bytes}")?;
    }
    if let Some(pricing) = model.pricing {
        let mut parts = vec![
            format!("input ${}", format_rate(pricing.input)),
            format!("output ${}", format_rate(pricing.output)),
        ];
        if pricing.cache_read > 0.0 {
            parts.push(format!("cache read ${}", format_rate(pricing.cache_read)));
        }
        if pricing.cache_write > 0.0 {
            parts.push(format!("cache write ${}", format_rate(pricing.cache_write)));
        }
        writeln!(out, "Pricing (USD / 1M tokens): {}", parts.join(", "))?;
    }
    Ok(())
}

fn format_tokens(tokens: u32) -> String {
    if tokens >= 1_000_000 && tokens.is_multiple_of(1_000_000) {
        format!("{}M", tokens / 1_000_000)
    } else if tokens >= 1_000 && tokens.is_multiple_of(1_000) {
        format!("{}k", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

fn format_rate(rate: f64) -> String {
    let formatted = format!("{rate:.4}");
    formatted
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use ox_core::catalog::CatalogSources;
    use serde_json::json;
    use tempfile::TempDir;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[tokio::test]
    async fn sync_writes_cache_respects_etag_and_force() {
        let server = MockServer::start().await;
        let payload = sample_models_dev_payload();

        Mock::given(method("GET"))
            .and(path("/api.json"))
            .and(header("if-none-match", "\"etag-v1\""))
            .respond_with(ResponseTemplate::new(304))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("etag", "\"etag-v1\"")
                    .set_body_json(&payload),
            )
            .expect(2)
            .mount(&server)
            .await;

        let dir = TempDir::new().unwrap();
        let cache_path = dir.path().join("catalog/models.toml");
        let url = format!("{}/api.json", server.uri());

        let mut first_out = Vec::new();
        run_models_sync(
            &cache_sync_options(&url, &cache_path, false),
            &mut first_out,
        )
        .await
        .unwrap();
        let first_text = String::from_utf8(first_out).unwrap();
        assert!(first_text.contains("Synced 3 models"), "{first_text}");
        assert!(cache_path.is_file());
        assert!(cache_path.with_file_name(META_FILENAME).is_file());

        let sources = CatalogSources {
            cache_path: Some(cache_path.clone()),
            user_path: None,
            project_path: None,
        };
        let catalog = ModelCatalog::load_layers(&sources).unwrap();
        let acme = catalog.get("acme-pro-1").unwrap();
        assert_eq!(acme.display_name(), "Acme Pro 1");
        assert_eq!(acme.wire, ProviderWire::Anthropic);
        assert_eq!(
            acme.supported_efforts,
            vec![
                ReasoningEffort::Off,
                ReasoningEffort::Low,
                ReasoningEffort::High,
                ReasoningEffort::Max
            ]
        );
        assert_eq!(acme.pricing.unwrap().cache_read, 0.3);
        assert!(catalog.get("nova-embed-1").is_none());
        assert!(catalog.get("ignored-model").is_none());

        // Second sync without --force hits 304 Not Modified via stored ETag.
        let mut second_out = Vec::new();
        run_models_sync(
            &cache_sync_options(&url, &cache_path, false),
            &mut second_out,
        )
        .await
        .unwrap();
        let second_text = String::from_utf8(second_out).unwrap();
        assert!(second_text.contains("already up to date"), "{second_text}");

        // Forced sync bypasses ETag and re-downloads.
        let mut forced_out = Vec::new();
        run_models_sync(
            &cache_sync_options(&url, &cache_path, true),
            &mut forced_out,
        )
        .await
        .unwrap();
        let forced_text = String::from_utf8(forced_out).unwrap();
        assert!(forced_text.contains("Synced 3 models"), "{forced_text}");
    }

    #[tokio::test]
    async fn sync_preserves_existing_cache_and_meta_on_http_error_or_malformed_json() {
        let dir = TempDir::new().unwrap();
        let cache_path = dir.path().join("catalog/models.toml");
        let meta_path = cache_path.with_file_name(META_FILENAME);
        std::fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        std::fs::write(&cache_path, "sentinel-cache").unwrap();
        std::fs::write(
            &meta_path,
            r#"{"etag":"\"v0\"","synced_at":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/error"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/malformed"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{not json"))
            .mount(&server)
            .await;

        let mut out = Vec::new();
        let err = run_models_sync(
            &cache_sync_options(&format!("{}/error", server.uri()), &cache_path, true),
            &mut out,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("503"), "{err}");

        let err = run_models_sync(
            &cache_sync_options(&format!("{}/malformed", server.uri()), &cache_path, true),
            &mut out,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("parse"), "{err}");

        assert_eq!(
            std::fs::read_to_string(&cache_path).unwrap(),
            "sentinel-cache"
        );
        assert!(std::fs::read_to_string(&meta_path).unwrap().contains("v0"));
    }

    #[tokio::test]
    async fn sync_ignores_stale_meta_when_cache_file_deleted() {
        let server = MockServer::start().await;
        let payload = sample_models_dev_payload();

        Mock::given(method("GET"))
            .and(path("/api.json"))
            .and(header("if-none-match", "\"stale-etag\""))
            .respond_with(ResponseTemplate::new(304))
            .expect(0)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("etag", "\"fresh-etag\"")
                    .set_body_json(&payload),
            )
            .expect(1)
            .mount(&server)
            .await;

        let dir = TempDir::new().unwrap();
        let cache_path = dir.path().join("catalog/models.toml");
        let meta_path = cache_path.with_file_name(META_FILENAME);
        std::fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        std::fs::write(
            &meta_path,
            r#"{"etag":"\"stale-etag\"","synced_at":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();

        let mut out = Vec::new();
        run_models_sync(
            &cache_sync_options(&format!("{}/api.json", server.uri()), &cache_path, false),
            &mut out,
        )
        .await
        .unwrap();
        assert!(cache_path.is_file());
        assert!(
            std::fs::read_to_string(&meta_path)
                .unwrap()
                .contains("fresh-etag")
        );
    }

    #[tokio::test]
    async fn sync_rejects_empty_or_missing_builtin_provider_payload() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/partial"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "anthropic": {
                    "models": {
                        "acme-pro-1": {
                            "id": "acme-pro-1",
                            "limit": { "context": 200_000, "output": 32_000 }
                        }
                    }
                }
            })))
            .mount(&server)
            .await;

        let dir = TempDir::new().unwrap();
        let cache_path = dir.path().join("catalog/models.toml");
        let mut out = Vec::new();
        let err = run_models_sync(
            &cache_sync_options(&format!("{}/partial", server.uri()), &cache_path, true),
            &mut out,
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("openai") && msg.contains("google"), "{msg}");
        assert!(!cache_path.exists());
    }

    #[tokio::test]
    async fn sync_output_overrides_and_check_mode() {
        let server = MockServer::start().await;
        let payload = sample_models_dev_payload();
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&payload))
            .mount(&server)
            .await;

        let dir = TempDir::new().unwrap();
        let out_path = dir.path().join("models.toml");
        let overrides_path = dir.path().join("overrides.toml");
        std::fs::write(
            &overrides_path,
            indoc! {r#"
                [[models]]
                id = "showcase-synth-1"
                name = "Showcase Synth 1"
                provider_wire = "google"
                context_window = 1048576
                max_output_tokens = 65536
                supports_reasoning = true
                supported_efforts = ["low", "medium", "high"]
                input_modalities = ["text", "image"]
            "#},
        )
        .unwrap();

        let url = format!("{}/api.json", server.uri());
        let mut write_out = Vec::new();
        run_models_sync(
            &SyncOptions {
                url: url.clone(),
                dest_path: out_path.clone(),
                overrides_path: Some(overrides_path.clone()),
                force: true,
                check: false,
                write_meta: false,
            },
            &mut write_out,
        )
        .await
        .unwrap();

        assert!(out_path.is_file());
        assert!(!out_path.with_file_name(META_FILENAME).exists());
        let parsed = ModelCatalog::from_toml(&std::fs::read_to_string(&out_path).unwrap()).unwrap();
        assert!(parsed.get("showcase-synth-1").is_some());
        assert!(parsed.get("acme-pro-1").is_some());

        // --check tolerates formatting-only differences (for example after taplo format).
        let reformatted = format!(
            "# reformatted\n\n{}\n",
            std::fs::read_to_string(&out_path).unwrap()
        );
        std::fs::write(&out_path, reformatted).unwrap();
        let mut check_out = Vec::new();
        run_models_sync(
            &SyncOptions {
                url: url.clone(),
                dest_path: out_path.clone(),
                overrides_path: Some(overrides_path.clone()),
                force: true,
                check: true,
                write_meta: false,
            },
            &mut check_out,
        )
        .await
        .unwrap();
        assert!(
            String::from_utf8(check_out)
                .unwrap()
                .contains("is up to date")
        );

        // --check fails without overwriting when output differs.
        std::fs::write(&out_path, "# stale\n").unwrap();
        let mut stale_out = Vec::new();
        let err = run_models_sync(
            &SyncOptions {
                url,
                dest_path: out_path.clone(),
                overrides_path: Some(overrides_path),
                force: true,
                check: true,
                write_meta: false,
            },
            &mut stale_out,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("out of date"), "{err}");
        assert_eq!(std::fs::read_to_string(&out_path).unwrap(), "# stale\n");
    }

    #[test]
    fn parse_models_dev_json_handles_edge_cases() {
        let payload = json!({
            "anthropic": {
                "models": {
                    "acme-valid": {
                        "id": "acme-valid",
                        "name": "Acme Valid",
                        "reasoning": true,
                        "reasoning_options": [
                            { "type": "effort", "values": ["none", "minimal", "high", "xhigh"] }
                        ],
                        "limit": { "context": 16_000, "output": 32_000 },
                        "modalities": { "input": ["image", "pdf"], "output": ["text"] },
                        "cost": { "input": 2.5, "output": 10.0, "cache_read": -1.0, "cache_write": 0.5 }
                    },
                    "acme-empty-out": {
                        "id": "acme-empty-out",
                        "limit": { "context": 16_000, "output": 4_000 },
                        "modalities": { "input": ["text"], "output": [] }
                    },
                    "acme-audio-out": {
                        "id": "acme-audio-out",
                        "limit": { "context": 16_000, "output": 4_000 },
                        "modalities": { "input": ["text"], "output": ["audio"] }
                    },
                    "acme-zero-limit": {
                        "id": "acme-zero-limit",
                        "limit": { "context": 16_000, "output": 0 }
                    }
                }
            },
            "openai": {
                "models": {
                    "nova-chat": {
                        "id": "nova-chat",
                        "limit": { "context": 128_000, "output": 16_384 }
                    },
                    "nova-embed": {
                        "id": "nova-embed",
                        "type": "embedding",
                        "limit": { "context": 8_192, "output": 1_024 }
                    }
                }
            },
            "google": {
                "models": {
                    "orion-chat": {
                        "id": "orion-chat",
                        "limit": { "context": 1_000_000, "output": 64_000 }
                    }
                }
            }
        });

        let models = parse_models_dev_json(&payload.to_string()).unwrap();
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["acme-valid", "nova-chat", "orion-chat"]);

        let acme = &models[0];
        assert_eq!(acme.context_window, 16_000);
        assert_eq!(acme.max_output_tokens, 16_000);
        assert_eq!(
            acme.supported_efforts,
            vec![
                ReasoningEffort::Off,
                ReasoningEffort::High,
                ReasoningEffort::Xhigh
            ]
        );
        assert_eq!(
            acme.input_modalities,
            vec![
                InputModality::Text,
                InputModality::Image,
                InputModality::Pdf
            ]
        );
        let pricing = acme.pricing.unwrap();
        assert_eq!(pricing.input, 2.5);
        assert_eq!(pricing.output, 10.0);
        assert_eq!(pricing.cache_read, 0.0);
        assert_eq!(pricing.cache_write, 0.5);
    }

    #[test]
    fn list_and_info_render_filtered_models_and_details() {
        let catalog = ModelCatalog::from_toml(indoc! {r#"
            [[models]]
            id = "acme-pro-1"
            name = "Acme Pro 1"
            provider_wire = "anthropic"
            context_window = 200000
            max_output_tokens = 64000
            supports_reasoning = true
            supported_efforts = ["low", "medium", "high"]
            input_modalities = ["text", "image", "pdf"]
            max_attachment_bytes = 1048576
            pricing = { input = 3.0, output = 15.0, cache_read = 0.3, cache_write = 3.75 }

            [[models]]
            id = "nova-fast-2"
            name = "Nova Fast 2"
            provider_wire = "openai"
            context_window = 128000
            max_output_tokens = 16384
            input_modalities = ["text"]
        "#})
        .unwrap();

        let mut list_out = Vec::new();
        write_models_list(&catalog, Some("acme"), &mut list_out).unwrap();
        let list_text = String::from_utf8(list_out).unwrap();
        assert!(list_text.contains("acme-pro-1"), "{list_text}");
        assert!(list_text.contains("$3 / $15"), "{list_text}");
        assert!(!list_text.contains("nova-fast-2"), "{list_text}");

        let mut miss_out = Vec::new();
        write_models_list(&catalog, Some("nonexistent"), &mut miss_out).unwrap();
        assert!(
            String::from_utf8(miss_out)
                .unwrap()
                .contains("No models matching `nonexistent`.")
        );

        let mut empty_out = Vec::new();
        write_models_list(&ModelCatalog::default(), None, &mut empty_out).unwrap();
        assert!(
            String::from_utf8(empty_out)
                .unwrap()
                .contains("No models found.")
        );

        let mut info_out = Vec::new();
        write_model_info(&catalog, "acme-pro-1", &mut info_out).unwrap();
        let info_text = String::from_utf8(info_out).unwrap();
        assert!(info_text.contains("ID: acme-pro-1"), "{info_text}");
        assert!(info_text.contains("Provider: anthropic"), "{info_text}");
        assert!(
            info_text.contains("Supported efforts: low, medium, high"),
            "{info_text}"
        );
        assert!(
            info_text.contains("Max attachment bytes: 1048576"),
            "{info_text}"
        );
        assert!(
            info_text.contains(
                "Pricing (USD / 1M tokens): input $3, output $15, cache read $0.3, cache write $3.75"
            ),
            "{info_text}"
        );

        let mut plain_out = Vec::new();
        write_model_info(&catalog, "nova-fast-2", &mut plain_out).unwrap();
        let plain_text = String::from_utf8(plain_out).unwrap();
        assert!(plain_text.contains("Reasoning: no"), "{plain_text}");
        assert!(!plain_text.contains("Supported efforts:"), "{plain_text}");
        assert!(!plain_text.contains("Pricing"), "{plain_text}");

        let mut err_out = Vec::new();
        let err = write_model_info(&catalog, "missing-model", &mut err_out).unwrap_err();
        assert!(err.to_string().contains("ox models sync"), "{err}");
    }

    fn cache_sync_options(url: &str, cache_path: &Path, force: bool) -> SyncOptions {
        SyncOptions {
            url: url.to_owned(),
            dest_path: cache_path.to_path_buf(),
            overrides_path: None,
            force,
            check: false,
            write_meta: true,
        }
    }

    fn sample_models_dev_payload() -> serde_json::Value {
        json!({
            "anthropic": {
                "models": {
                    "acme-pro-1": {
                        "id": "acme-pro-1",
                        "name": "Acme Pro 1",
                        "reasoning": true,
                        "reasoning_options": [
                            { "type": "toggle" },
                            { "type": "effort", "values": ["none", "low", "high", "max"] }
                        ],
                        "limit": { "context": 200_000, "output": 64_000 },
                        "modalities": { "input": ["text", "image", "pdf"], "output": ["text"] },
                        "cost": { "input": 3.0, "output": 15.0, "cache_read": 0.3, "cache_write": 3.75 }
                    }
                }
            },
            "openai": {
                "models": {
                    "nova-embed-1": {
                        "id": "nova-embed-1",
                        "type": "embedding",
                        "limit": { "context": 8192, "output": 1024 }
                    },
                    "nova-fast-2": {
                        "id": "nova-fast-2",
                        "name": "Nova Fast 2",
                        "reasoning": false,
                        "limit": { "context": 128_000, "output": 16_384 },
                        "modalities": { "input": ["text", "image"], "output": ["text"] },
                        "cost": { "input": 0.5, "output": 2.0 }
                    }
                }
            },
            "google": {
                "models": {
                    "orion-lite-1": {
                        "id": "orion-lite-1",
                        "name": "Orion Lite 1",
                        "reasoning": true,
                        "limit": { "context": 1_048_576, "output": 65_536 },
                        "modalities": { "input": ["text", "image"], "output": ["text"] },
                        "cost": { "input": 0.25, "output": 1.0 }
                    }
                }
            },
            "thirdparty": {
                "models": {
                    "ignored-model": {
                        "id": "ignored-model",
                        "limit": { "context": 64_000, "output": 4_096 }
                    }
                }
            }
        })
    }
}
