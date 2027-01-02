//! Data-driven model catalog storing objective model metadata.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ox_sys::fs::read_optional;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::client::{ReasoningEffort, Usage};
use crate::config::{ModelConfig, ProviderWire};

pub use ox_protocol::plugin::InputModality;

const BUILTIN_CATALOG_TOML: &str = include_str!("../catalog/models.toml");

/// Errors produced while loading a model catalog.
#[derive(Debug, Error)]
pub enum CatalogError {
    /// Failed to read a catalog file from disk.
    #[error("failed to read model catalog {path}: {source}")]
    Io {
        /// Path to the unreadable catalog file.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Failed to parse TOML catalog data.
    #[error("{}", format_toml_error(.path.as_deref(), .source))]
    Toml {
        /// Path to the invalid catalog file, when parsed from disk.
        path: Option<PathBuf>,
        /// Underlying TOML parse error.
        source: toml::de::Error,
    },
    /// A catalog entry or model config referenced an unknown `extends` base model.
    #[error("{}", format_unknown_base_error(.path.as_deref(), .id, .extends))]
    UnknownBaseModel {
        /// Path to the catalog file, when loaded from disk.
        path: Option<PathBuf>,
        /// Identifier of the model entry declaring `extends`.
        id: String,
        /// Unresolved base model identifier.
        extends: String,
    },
    /// A standalone catalog entry omitted required fields and had no base model to inherit from.
    #[error("{}", format_incomplete_model_error(.path.as_deref(), .id, .missing))]
    IncompleteModel {
        /// Path to the catalog file, when loaded from disk.
        path: Option<PathBuf>,
        /// Identifier of the incomplete model entry.
        id: String,
        /// Required fields missing from the entry.
        missing: Vec<&'static str>,
    },
}

fn format_toml_error(path: Option<&Path>, source: &toml::de::Error) -> String {
    match path {
        Some(path) => format!("failed to parse model catalog {}: {source}", path.display()),
        None => format!("failed to parse model catalog: {source}"),
    }
}

fn format_unknown_base_error(path: Option<&Path>, id: &str, extends: &str) -> String {
    match path {
        Some(path) => {
            let path = path.display();
            format!("model `{id}` in {path} extends unknown base model `{extends}`")
        }
        None => format!("model `{id}` extends unknown base model `{extends}`"),
    }
}

fn format_incomplete_model_error(
    path: Option<&Path>,
    id: &str,
    missing: &[&'static str],
) -> String {
    let fields = missing.join(", ");
    match path {
        Some(path) => {
            let path = path.display();
            format!("model `{id}` in {path} is missing required fields: {fields}")
        }
        None => format!("model `{id}` is missing required fields: {fields}"),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawModelPricing {
    input: f64,
    output: f64,
    #[serde(default)]
    cache_read: f64,
    #[serde(default)]
    cache_write: f64,
}

/// Optional per-model token pricing rates in USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawModelPricing")]
pub struct ModelPricing {
    /// Cost in USD per million input tokens.
    pub input: f64,
    /// Cost in USD per million output tokens.
    pub output: f64,
    /// Cost in USD per million cache-read input tokens.
    #[serde(skip_serializing_if = "is_zero")]
    pub cache_read: f64,
    /// Cost in USD per million cache-write input tokens.
    #[serde(skip_serializing_if = "is_zero")]
    pub cache_write: f64,
}

impl TryFrom<RawModelPricing> for ModelPricing {
    type Error = String;

    fn try_from(raw: RawModelPricing) -> Result<Self, Self::Error> {
        Ok(Self {
            input: validate_rate("input", raw.input)?,
            output: validate_rate("output", raw.output)?,
            cache_read: validate_rate("cache_read", raw.cache_read)?,
            cache_write: validate_rate("cache_write", raw.cache_write)?,
        })
    }
}

impl ModelPricing {
    /// Returns `true` when every pricing rate is finite and non-negative.
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.input.is_finite()
            && self.input >= 0.0
            && self.output.is_finite()
            && self.output >= 0.0
            && self.cache_read.is_finite()
            && self.cache_read >= 0.0
            && self.cache_write.is_finite()
            && self.cache_write >= 0.0
    }

    /// Estimates the cost in micro-dollars (1 USD = 1,000,000 micros) for `usage`.
    ///
    /// Rates are in USD per million tokens, so multiplying token counts by their rates yields
    /// micro-dollars directly. `reasoning_tokens` is excluded because providers already count
    /// reasoning tokens inside `output_tokens`, and `input_tokens` is already net of
    /// `cache_read_tokens`. Returns `None` when any rate is invalid or the total is non-finite or
    /// negative, and saturates at `i64::MAX` on overflow.
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "f64 token cost arithmetic rounds to micro-dollars and saturates at i64::MAX"
    )]
    pub fn estimate_cost_micros(&self, usage: &Usage) -> Option<i64> {
        let rounded = self.estimate_cost_micros_f64(usage)?.round();
        if rounded >= i64::MAX as f64 {
            Some(i64::MAX)
        } else {
            Some(rounded as i64)
        }
    }

    /// Estimates the cost in USD for `usage`, rounded to micro-dollar resolution.
    ///
    /// Returns `None` when any rate is invalid or the total is non-finite or negative.
    #[must_use]
    pub fn estimate_cost_usd(&self, usage: &Usage) -> Option<f64> {
        Some(self.estimate_cost_micros_f64(usage)?.round() / 1_000_000.0)
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "token counts convert to f64 for floating-point USD cost estimation"
    )]
    fn estimate_cost_micros_f64(&self, usage: &Usage) -> Option<f64> {
        if !self.is_valid() {
            return None;
        }
        let total = (usage.input_tokens as f64) * self.input
            + (usage.output_tokens as f64) * self.output
            + (usage.cache_read_tokens as f64) * self.cache_read
            + (usage.cache_write_tokens as f64) * self.cache_write;
        (total.is_finite() && total >= 0.0).then_some(total)
    }
}

/// Objective metadata for a single model in a [`ModelCatalog`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogModel {
    /// Unique wire model identifier.
    pub id: String,
    /// Optional human-friendly display name shown in the TUI.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Provider wire protocol used to talk to this model.
    #[serde(rename = "provider_wire")]
    pub wire: ProviderWire,
    /// Maximum input context window in tokens.
    pub context_window: u32,
    /// Maximum output tokens per response.
    pub max_output_tokens: u32,
    /// Whether the model supports explicit reasoning effort controls.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_reasoning: bool,
    /// Optional list of reasoning effort levels accepted by this model.
    ///
    /// When empty and `supports_reasoning` is `true`, any [`ReasoningEffort`] passes through.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_efforts: Vec<ReasoningEffort>,
    /// Input modalities accepted by this model (defaults to text only).
    #[serde(default = "default_input_modalities")]
    pub input_modalities: Vec<InputModality>,
    /// Optional maximum attachment payload size in bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_attachment_bytes: Option<u64>,
    /// Optional user-configured token pricing rates in USD per million tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricing>,
}

impl CatalogModel {
    /// Returns the human-friendly display name if set, falling back to [`Self::id`].
    #[must_use]
    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }

    /// Returns `true` when this model accepts attachments with the given MIME `media_type`.
    #[must_use]
    pub fn supports_media_type(&self, media_type: &str) -> bool {
        let mime = crate::attachments::strip_mime_params(media_type);
        let Some((ty, subtype)) = mime.split_once('/') else {
            return false;
        };
        if subtype.is_empty() {
            return false;
        }
        let modality = if crate::attachments::is_text_media_type(media_type) {
            InputModality::Text
        } else if ty.eq_ignore_ascii_case("image") {
            InputModality::Image
        } else if ty.eq_ignore_ascii_case("application") && subtype.eq_ignore_ascii_case("pdf") {
            InputModality::Pdf
        } else if ty.eq_ignore_ascii_case("audio") {
            InputModality::Audio
        } else if ty.eq_ignore_ascii_case("video") {
            InputModality::Video
        } else {
            return false;
        };
        self.input_modalities.contains(&modality)
    }

    /// Clamps a requested [`ReasoningEffort`] to what this model supports.
    ///
    /// - Returns `None` when `supports_reasoning` is `false`.
    /// - Returns `Some(requested)` unchanged when `supported_efforts` is empty.
    /// - Otherwise returns the highest supported effort not exceeding `requested`, falling back to
    ///   the lowest supported effort when all supported levels exceed `requested`.
    #[must_use]
    pub fn clamp_reasoning_effort(&self, requested: ReasoningEffort) -> Option<ReasoningEffort> {
        if !self.supports_reasoning {
            return None;
        }
        if self.supported_efforts.is_empty() {
            return Some(requested);
        }
        if self.supported_efforts.contains(&requested) {
            return Some(requested);
        }
        self.supported_efforts
            .iter()
            .copied()
            .filter(|&effort| effort <= requested)
            .max()
            .or_else(|| self.supported_efforts.iter().copied().min())
    }

    /// Returns the reasoning effort levels supported by this model in ascending order.
    ///
    /// Returns an empty list when `supports_reasoning` is `false`, and all [`ReasoningEffort::ALL`]
    /// levels when `supports_reasoning` is `true` and `supported_efforts` is unconstrained.
    #[must_use]
    pub fn effective_supported_efforts(&self) -> Vec<ReasoningEffort> {
        if !self.supports_reasoning {
            return Vec::new();
        }
        if self.supported_efforts.is_empty() {
            return ReasoningEffort::ALL.to_vec();
        }
        let mut levels = self.supported_efforts.clone();
        levels.sort_unstable();
        levels.dedup();
        levels
    }

    /// Estimates the cost in micro-dollars for `usage` using [`Self::pricing`], returning `None`
    /// when pricing is unset or invalid.
    #[must_use]
    pub fn estimate_cost_micros(&self, usage: &Usage) -> Option<i64> {
        self.pricing?.estimate_cost_micros(usage)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCatalogModel {
    id: String,
    extends: Option<String>,
    name: Option<String>,
    #[serde(rename = "provider_wire")]
    wire: Option<ProviderWire>,
    context_window: Option<u32>,
    max_output_tokens: Option<u32>,
    supports_reasoning: Option<bool>,
    supported_efforts: Option<Vec<ReasoningEffort>>,
    input_modalities: Option<Vec<InputModality>>,
    max_attachment_bytes: Option<u64>,
    pricing: Option<ModelPricing>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCatalog {
    #[serde(default)]
    models: Vec<RawCatalogModel>,
}

/// Optional filesystem paths for layered [`ModelCatalog`] loading.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CatalogSources {
    /// Synced catalog cache file (`$XDG_CACHE_HOME/ox/catalog/models.toml`).
    pub cache_path: Option<PathBuf>,
    /// User override catalog file (`$XDG_CONFIG_HOME/ox/models.toml`).
    pub user_path: Option<PathBuf>,
    /// Trusted project override catalog file (`.ox/models.toml`).
    pub project_path: Option<PathBuf>,
}

/// Collection of [`CatalogModel`] entries keyed by model identifier.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ModelCatalog {
    models: BTreeMap<String, CatalogModel>,
}

impl ModelCatalog {
    /// Loads the built-in model catalog bundled in `crates/ox-core/catalog/models.toml`.
    #[must_use]
    pub fn builtin() -> Self {
        Self::from_toml(BUILTIN_CATALOG_TOML).expect("bundled models.toml must be valid")
    }

    /// Parses a [`ModelCatalog`] from TOML data.
    pub fn from_toml(input: &str) -> Result<Self, CatalogError> {
        let mut catalog = Self::default();
        catalog.apply_toml(input)?;
        Ok(catalog)
    }

    /// Merges TOML model entries into `self` in document order.
    ///
    /// Entries whose `id` matches an existing model (exact or slash-suffix) or that declare
    /// `extends` patch only the specified fields onto that base entry. Brand-new standalone
    /// entries without `extends` require `provider_wire`, `context_window`, and
    /// `max_output_tokens`.
    pub fn apply_toml(&mut self, input: &str) -> Result<(), CatalogError> {
        self.apply_toml_with_path(input, None)
    }

    fn apply_toml_with_path(
        &mut self,
        input: &str,
        source_path: Option<&Path>,
    ) -> Result<(), CatalogError> {
        let raw: RawCatalog = toml::from_str(input).map_err(|source| CatalogError::Toml {
            path: source_path.map(Path::to_path_buf),
            source,
        })?;
        for overlay in raw.models {
            let mut entry = self.resolve_overlay_base(&overlay, source_path)?;
            entry.id = overlay.id;
            if let Some(name) = overlay.name {
                entry.name = Some(name);
            }
            if let Some(wire) = overlay.wire {
                entry.wire = wire;
            }
            if let Some(context_window) = overlay.context_window {
                entry.context_window = context_window;
            }
            if let Some(max_output_tokens) = overlay.max_output_tokens {
                entry.max_output_tokens = max_output_tokens;
            }
            if let Some(supports_reasoning) = overlay.supports_reasoning {
                entry.supports_reasoning = supports_reasoning;
            }
            if let Some(supported_efforts) = overlay.supported_efforts {
                entry.supported_efforts = supported_efforts;
            }
            if let Some(input_modalities) = overlay.input_modalities {
                entry.input_modalities = input_modalities;
            }
            if let Some(max_attachment_bytes) = overlay.max_attachment_bytes {
                entry.max_attachment_bytes = Some(max_attachment_bytes);
            }
            if let Some(pricing) = overlay.pricing {
                entry.pricing = Some(pricing);
            }
            self.models.insert(entry.id.clone(), entry);
        }
        Ok(())
    }

    fn resolve_overlay_base(
        &self,
        overlay: &RawCatalogModel,
        source_path: Option<&Path>,
    ) -> Result<CatalogModel, CatalogError> {
        if let Some(extends) = overlay.extends.as_deref() {
            return self
                .get(extends)
                .cloned()
                .ok_or_else(|| CatalogError::UnknownBaseModel {
                    path: source_path.map(Path::to_path_buf),
                    id: overlay.id.clone(),
                    extends: extends.to_owned(),
                });
        }

        if let Some(existing) = self.get(&overlay.id) {
            return Ok(existing.clone());
        }

        let (Some(wire), Some(context_window), Some(max_output_tokens)) = (
            overlay.wire,
            overlay.context_window,
            overlay.max_output_tokens,
        ) else {
            let mut missing = Vec::new();
            if overlay.wire.is_none() {
                missing.push("provider_wire");
            }
            if overlay.context_window.is_none() {
                missing.push("context_window");
            }
            if overlay.max_output_tokens.is_none() {
                missing.push("max_output_tokens");
            }
            return Err(CatalogError::IncompleteModel {
                path: source_path.map(Path::to_path_buf),
                id: overlay.id.clone(),
                missing,
            });
        };

        Ok(CatalogModel {
            id: overlay.id.clone(),
            name: None,
            wire,
            context_window,
            max_output_tokens,
            supports_reasoning: false,
            supported_efforts: Vec::new(),
            input_modalities: default_input_modalities(),
            max_attachment_bytes: None,
            pricing: None,
        })
    }

    /// Loads the built-in catalog merged with optional cache, user, and project override files in
    /// ascending precedence: built-in -> cache -> user -> project.
    ///
    /// Missing files are ignored.
    pub fn load_layers(sources: &CatalogSources) -> Result<Self, CatalogError> {
        let mut catalog = Self::builtin();
        for path in [
            sources.cache_path.as_deref(),
            sources.user_path.as_deref(),
            sources.project_path.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(raw) = read_optional(path).map_err(|source| CatalogError::Io {
                path: path.to_path_buf(),
                source,
            })? {
                catalog.apply_toml_with_path(&raw, Some(path))?;
            }
        }
        Ok(catalog)
    }

    /// Loads the built-in catalog merged with explicit optional user and project override files.
    ///
    /// Missing files are ignored. Project entries take precedence over user entries, which take
    /// precedence over built-in entries. Entries may omit unchanged fields when patching an
    /// existing model or declaring `extends`.
    pub fn load_from(
        user_path: Option<&Path>,
        project_path: Option<&Path>,
    ) -> Result<Self, CatalogError> {
        Self::load_layers(&CatalogSources {
            cache_path: None,
            user_path: user_path.map(Path::to_path_buf),
            project_path: project_path.map(Path::to_path_buf),
        })
    }

    /// Validates that every explicit `extends` target declared in `[models.<key>]` resolves in
    /// this catalog.
    pub fn validate_model_configs(
        &self,
        models: &BTreeMap<String, ModelConfig>,
    ) -> Result<(), CatalogError> {
        for model_cfg in models.values() {
            if let Some(extends) = model_cfg.extends.as_deref()
                && self.get(extends).is_none()
            {
                return Err(CatalogError::UnknownBaseModel {
                    path: None,
                    id: model_cfg.model.clone(),
                    extends: extends.to_owned(),
                });
            }
        }
        Ok(())
    }

    /// Resolves the base [`CatalogModel`] for `model_cfg`, checking `model_cfg.extends` first and
    /// falling back to `model_cfg.model`.
    #[must_use]
    pub fn resolve_for_config(&self, model_cfg: &ModelConfig) -> Option<&CatalogModel> {
        model_cfg
            .extends
            .as_deref()
            .and_then(|base| self.get(base))
            .or_else(|| self.get(&model_cfg.model))
    }

    /// Resolves merged model metadata for `model_cfg`, layering explicit config overrides over
    /// the matched catalog entry and clamping the effective reasoning effort.
    #[must_use]
    pub fn resolve_metadata_for_config(
        &self,
        model_cfg: &ModelConfig,
        requested_effort: Option<ReasoningEffort>,
    ) -> ResolvedModelMetadata {
        merge_catalog_metadata(
            self.resolve_for_config(model_cfg),
            Some(model_cfg),
            requested_effort,
        )
    }

    /// Resolves model metadata directly from `model_id` in this catalog, clamping
    /// `requested_effort` when an entry matches and passing it through for unknown models.
    #[must_use]
    pub fn resolve_metadata_for_id(
        &self,
        model_id: &str,
        requested_effort: Option<ReasoningEffort>,
    ) -> ResolvedModelMetadata {
        merge_catalog_metadata(self.get(model_id), None, requested_effort)
    }

    /// Resolves the catalog display name and secondary picker description for `[models.<key>]`,
    /// omitting the model label or provider when already implied by `key`.
    #[must_use]
    pub fn describe_model_option(&self, key: &str, cfg: &ModelConfig) -> ModelOptionDescription {
        let display_name = self
            .resolve_for_config(cfg)
            .map(|entry| entry.display_name().to_owned());
        let model_label = display_name.as_deref().unwrap_or(cfg.model.as_str());
        let redundant_provider = key_implies_provider(key, &cfg.provider);
        let provider = &cfg.provider;
        let description = match (key == model_label, redundant_provider) {
            (true, true) => None,
            (true, false) => Some(provider.clone()),
            (false, true) => Some(model_label.to_owned()),
            (false, false) => Some(format!("{model_label} ({provider})")),
        };
        ModelOptionDescription {
            display_name,
            description,
        }
    }

    /// Merges another catalog into `self`, overriding entries with matching IDs.
    pub fn merge(&mut self, other: Self) {
        self.models.extend(other.models);
    }

    /// Clamps an optional [`ReasoningEffort`] against the catalog entry for `model_id`.
    ///
    /// Unknown models pass `requested` through unchanged.
    #[must_use]
    pub fn clamp_reasoning_effort(
        &self,
        model_id: &str,
        requested: Option<ReasoningEffort>,
    ) -> Option<ReasoningEffort> {
        let requested = requested?;
        match self.get(model_id) {
            Some(model) => model.clamp_reasoning_effort(requested),
            None => Some(requested),
        }
    }

    /// Returns the supported [`ReasoningEffort`] levels for `model_id` in ascending order.
    ///
    /// Unknown models return all [`ReasoningEffort::ALL`] levels.
    #[must_use]
    pub fn supported_efforts(&self, model_id: &str) -> Vec<ReasoningEffort> {
        match self.get(model_id) {
            Some(model) => model.effective_supported_efforts(),
            None => ReasoningEffort::ALL.to_vec(),
        }
    }

    /// Looks up a model by exact identifier, falling back to the longest matching slash-separated
    /// suffix when `id` contains `'/'` with non-empty segments.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&CatalogModel> {
        if let Some(model) = self.models.get(id) {
            return Some(model);
        }
        let mut rest = id;
        while let Some((prefix, suffix)) = rest.split_once('/') {
            if prefix.is_empty() || suffix.is_empty() {
                break;
            }
            if let Some(model) = self.models.get(suffix) {
                return Some(model);
            }
            rest = suffix;
        }
        None
    }

    /// Iterates over all models in deterministic ID order.
    pub fn models(&self) -> impl Iterator<Item = &CatalogModel> {
        self.models.values()
    }
}

/// Merged model metadata resolved from a [`ModelCatalog`] and optional [`ModelConfig`].
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedModelMetadata {
    /// Human-readable display name from the catalog, when matched.
    pub display_name: Option<String>,
    /// Effective token pricing rates after applying config overrides.
    pub pricing: Option<ModelPricing>,
    /// Effective context window in tokens after applying config overrides.
    pub context_window: Option<u64>,
    /// Effective maximum output tokens per turn after applying config overrides.
    pub max_output_tokens: Option<u32>,
    /// Effective reasoning effort clamped against the matched catalog model.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Matched [`CatalogModel`] entry, when present in the catalog.
    pub catalog_model: Option<CatalogModel>,
}

fn merge_catalog_metadata(
    catalog_entry: Option<&CatalogModel>,
    model_cfg: Option<&ModelConfig>,
    requested_effort: Option<ReasoningEffort>,
) -> ResolvedModelMetadata {
    let display_name = catalog_entry.map(|entry| entry.display_name().to_owned());
    let pricing = model_cfg
        .and_then(|cfg| cfg.pricing)
        .or_else(|| catalog_entry.and_then(|entry| entry.pricing));
    let context_window = model_cfg
        .and_then(|cfg| cfg.context_window.map(u64::from))
        .or_else(|| catalog_entry.map(|entry| u64::from(entry.context_window)));
    let max_output_tokens = model_cfg
        .and_then(|cfg| cfg.max_output_tokens)
        .or_else(|| catalog_entry.map(|entry| entry.max_output_tokens));
    let reasoning_effort = requested_effort
        .or_else(|| model_cfg.and_then(|cfg| cfg.reasoning_effort))
        .and_then(|effort| {
            catalog_entry.map_or(Some(effort), |entry| entry.clamp_reasoning_effort(effort))
        });

    ResolvedModelMetadata {
        display_name,
        pricing,
        context_window,
        max_output_tokens,
        reasoning_effort,
        catalog_model: catalog_entry.cloned(),
    }
}

/// Resolved display metadata for a configured model option (`[models.<key>]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelOptionDescription {
    /// Human-readable catalog display name when the model resolves in the catalog.
    pub display_name: Option<String>,
    /// Secondary picker description (display name, provider, or both), omitting parts already
    /// implied by the configured model key.
    pub description: Option<String>,
}

fn key_implies_provider(key: &str, provider: &str) -> bool {
    key == provider
        || key
            .strip_prefix(provider)
            .is_some_and(|rest| rest.starts_with('/') || rest.starts_with(':'))
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if passes field values by reference"
)]
fn is_zero(value: &f64) -> bool {
    *value == 0.0
}

fn validate_rate(field: &str, value: f64) -> Result<f64, String> {
    if !value.is_finite() || value < 0.0 {
        return Err(format!(
            "pricing.{field} must be a finite non-negative number, got {value}"
        ));
    }
    Ok(if value == 0.0 { 0.0 } else { value })
}

fn default_input_modalities() -> Vec<InputModality> {
    vec![InputModality::Text]
}

#[cfg(test)]
mod tests {
    use indoc::{formatdoc, indoc};
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn builtin_catalog_satisfies_structural_invariants() {
        let raw: RawCatalog =
            toml::from_str(BUILTIN_CATALOG_TOML).expect("bundled models.toml must parse");
        let catalog = ModelCatalog::builtin();
        let models: Vec<&CatalogModel> = catalog.models().collect();
        assert!(!models.is_empty(), "builtin catalog must not be empty");
        assert_eq!(
            raw.models.len(),
            models.len(),
            "bundled models.toml must not contain duplicate model IDs"
        );

        let mut prev_id: Option<&str> = None;

        for model in &models {
            assert!(!model.id.is_empty(), "model id must be non-empty");
            assert!(
                !model.display_name().is_empty(),
                "model `{}` display name must be non-empty",
                model.id
            );
            assert!(
                model.context_window > 0,
                "model `{}` context_window must be positive",
                model.id
            );
            assert!(
                model.max_output_tokens > 0 && model.max_output_tokens <= model.context_window,
                "model `{}` max_output_tokens ({}) must be in 1..={}",
                model.id,
                model.max_output_tokens,
                model.context_window
            );
            assert!(
                !model.input_modalities.is_empty() && model.supports_media_type("text/plain"),
                "model `{}` must accept text/plain",
                model.id
            );
            assert_eq!(
                catalog.get(&model.id),
                Some(*model),
                "lookup round-trip failed for `{}`",
                model.id
            );
            if let Some(prev) = prev_id {
                assert!(
                    prev < model.id.as_str(),
                    "models() must be strictly sorted by id: `{prev}` >= `{}`",
                    model.id
                );
            }
            prev_id = Some(model.id.as_str());
        }

        for wire in [
            ProviderWire::Anthropic,
            ProviderWire::OpenAi,
            ProviderWire::Google,
        ] {
            assert!(
                models.iter().any(|model| model.wire == wire),
                "builtin catalog must include at least one {wire:?} model"
            );
        }
    }

    #[test]
    fn overrides_toml_parses_cleanly_against_catalog_schema() {
        let overrides = include_str!("../catalog/overrides.toml");
        let catalog =
            ModelCatalog::from_toml(overrides).expect("catalog/overrides.toml must be valid");
        assert!(
            catalog.models().count() > 0,
            "catalog/overrides.toml must define at least one showcase model"
        );
    }

    #[test]
    fn from_toml_parses_and_rejects_unknown_fields() {
        let raw = indoc! {r#"
            [[models]]
            id = "custom-model"
            provider_wire = "openai"
            context_window = 128000
            max_output_tokens = 16384
        "#};

        let catalog = ModelCatalog::from_toml(raw).unwrap();
        let model = catalog.get("custom-model").unwrap();
        assert_eq!(model.wire, ProviderWire::OpenAi);
        assert_eq!(model.context_window, 128_000);
        assert_eq!(model.max_output_tokens, 16_384);
        assert!(!model.supports_reasoning);

        let bad = indoc! {r#"
            [[models]]
            id = "bad"
            provider_wire = "google"
            context_window = 1000
            max_output_tokens = 500
            unknown_key = true
        "#};
        assert!(matches!(
            ModelCatalog::from_toml(bad).unwrap_err(),
            CatalogError::Toml { path: None, .. }
        ));
    }

    #[test]
    fn merge_overrides_existing_entries_and_adds_new_ones() {
        let mut catalog = ModelCatalog::builtin();
        let existing_id = catalog.models().next().unwrap().id.clone();
        let overlay_toml = formatdoc! {r#"
            [[models]]
            id = "{existing_id}"
            provider_wire = "google"
            context_window = 2097152
            max_output_tokens = 131072
            supports_reasoning = true

            [[models]]
            id = "local-standard"
            provider_wire = "openai"
            context_window = 131072
            max_output_tokens = 16384
            supports_reasoning = true
        "#};
        let overlay = ModelCatalog::from_toml(&overlay_toml).unwrap();

        catalog.merge(overlay);

        assert_eq!(catalog.get(&existing_id).unwrap().context_window, 2_097_152);
        assert_eq!(
            catalog.get("local-standard").unwrap().wire,
            ProviderWire::OpenAi
        );
    }

    #[test]
    fn load_from_merges_user_and_project_layers_with_precedence() {
        let dir = TempDir::new().unwrap();
        let user_path = dir.path().join("user-models.toml");
        let project_path = dir.path().join("project-models.toml");
        let existing_id = ModelCatalog::builtin().models().next().unwrap().id.clone();

        std::fs::write(
            &user_path,
            formatdoc! {r#"
                [[models]]
                id = "{existing_id}"
                provider_wire = "google"
                context_window = 2000000
                max_output_tokens = 65536
                supports_reasoning = true
                supported_efforts = ["low", "medium", "high"]

                [[models]]
                id = "my-local-model"
                provider_wire = "openai"
                context_window = 32768
                max_output_tokens = 4096
                supports_reasoning = false
            "#},
        )
        .unwrap();

        std::fs::write(
            &project_path,
            formatdoc! {r#"
                [[models]]
                id = "{existing_id}"
                provider_wire = "google"
                context_window = 3000000
                max_output_tokens = 65536
                supports_reasoning = true
                supported_efforts = ["low", "high"]

                [[models]]
                id = "my-local-model"
                provider_wire = "openai"
                context_window = 65536
                max_output_tokens = 8192
                supports_reasoning = true
                supported_efforts = ["low", "high"]
            "#},
        )
        .unwrap();

        let catalog = ModelCatalog::load_from(Some(&user_path), Some(&project_path)).unwrap();

        let overridden = catalog.get(&existing_id).unwrap();
        assert_eq!(overridden.context_window, 3_000_000);
        assert_eq!(
            overridden.supported_efforts,
            vec![ReasoningEffort::Low, ReasoningEffort::High]
        );

        let local = catalog.get("my-local-model").unwrap();
        assert_eq!(local.context_window, 65_536);
        assert_eq!(local.max_output_tokens, 8_192);
        assert!(local.supports_reasoning);
        assert_eq!(
            local.supported_efforts,
            vec![ReasoningEffort::Low, ReasoningEffort::High]
        );
    }

    #[test]
    fn load_from_ignores_missing_files_and_propagates_errors() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("missing.toml");
        let catalog = ModelCatalog::load_from(Some(&missing), None).unwrap();
        assert_eq!(catalog, ModelCatalog::builtin());

        let io_err = ModelCatalog::load_from(Some(dir.path()), None).unwrap_err();
        assert!(matches!(io_err, CatalogError::Io { .. }));

        let bad_toml = dir.path().join("bad.toml");
        std::fs::write(
            &bad_toml,
            indoc! {"
                [[models]]
                unknown = true
            "},
        )
        .unwrap();
        let toml_err = ModelCatalog::load_from(None, Some(&bad_toml)).unwrap_err();
        assert!(matches!(
            &toml_err,
            CatalogError::Toml { path: Some(p), .. } if p == &bad_toml
        ));
        assert!(
            toml_err
                .to_string()
                .contains(&bad_toml.display().to_string())
        );
    }

    #[test]
    fn load_from_applies_partial_overlays_and_extends_in_precedence_order() {
        let dir = TempDir::new().unwrap();
        let user_path = dir.path().join("user-models.toml");
        let project_path = dir.path().join("project-models.toml");
        let builtin = ModelCatalog::builtin();
        let base = builtin.models().next().unwrap().clone();
        let base_id = &base.id;

        std::fs::write(
            &user_path,
            formatdoc! {r#"
                [[models]]
                id = "{base_id}"
                pricing = {{ input = 1.5, output = 6.0 }}

                [[models]]
                id = "gateway/{base_id}"
                pricing = {{ input = 2.0, output = 8.0 }}

                [[models]]
                id = "custom-deployment"
                extends = "{base_id}"
                context_window = 500000
            "#},
        )
        .unwrap();

        std::fs::write(
            &project_path,
            indoc! {r#"
                [[models]]
                id = "project-deployment"
                extends = "custom-deployment"
                pricing = { input = 0.5, output = 2.5 }
            "#},
        )
        .unwrap();

        let catalog = ModelCatalog::load_from(Some(&user_path), Some(&project_path)).unwrap();

        let patched_builtin = catalog.get(base_id).unwrap();
        assert_eq!(patched_builtin.wire, base.wire);
        assert_eq!(patched_builtin.context_window, base.context_window);
        assert_eq!(patched_builtin.max_output_tokens, base.max_output_tokens);
        assert_eq!(
            patched_builtin.pricing,
            Some(ModelPricing {
                input: 1.5,
                output: 6.0,
                cache_read: 0.0,
                cache_write: 0.0,
            })
        );

        let gateway_entry = catalog.get(&format!("gateway/{base_id}")).unwrap();
        assert_eq!(gateway_entry.id, format!("gateway/{base_id}"));
        assert_eq!(gateway_entry.context_window, base.context_window);
        assert_eq!(gateway_entry.pricing.unwrap().input, 2.0);

        let project_entry = catalog.get("project-deployment").unwrap();
        assert_eq!(project_entry.id, "project-deployment");
        assert_eq!(project_entry.wire, base.wire);
        assert_eq!(project_entry.context_window, 500_000);
        assert_eq!(project_entry.max_output_tokens, base.max_output_tokens);
        assert_eq!(project_entry.pricing.unwrap().output, 2.5);
    }

    #[test]
    fn load_from_rejects_unknown_base_and_incomplete_standalone_models() {
        let dir = TempDir::new().unwrap();
        let unknown_base_path = dir.path().join("unknown-base.toml");
        let incomplete_path = dir.path().join("incomplete.toml");

        std::fs::write(
            &unknown_base_path,
            indoc! {r#"
                [[models]]
                id = "custom-alias"
                extends = "nonexistent-base"
            "#},
        )
        .unwrap();

        let unknown_err = ModelCatalog::load_from(Some(&unknown_base_path), None).unwrap_err();
        assert!(matches!(
            &unknown_err,
            CatalogError::UnknownBaseModel {
                path: Some(path),
                id,
                extends,
            } if path == &unknown_base_path && id == "custom-alias" && extends == "nonexistent-base"
        ));

        std::fs::write(
            &incomplete_path,
            indoc! {r#"
                [[models]]
                id = "brand-new-partial"
                context_window = 64000
            "#},
        )
        .unwrap();

        let incomplete_err = ModelCatalog::load_from(None, Some(&incomplete_path)).unwrap_err();
        assert!(matches!(
            &incomplete_err,
            CatalogError::IncompleteModel {
                path: Some(path),
                id,
                missing,
            } if path == &incomplete_path
                && id == "brand-new-partial"
                && missing == &["provider_wire", "max_output_tokens"]
        ));
    }

    #[test]
    fn validate_model_configs_and_resolve_for_config_keep_shared_wire_aliases_independent() {
        let catalog = ModelCatalog::from_toml(indoc! {r#"
            [[models]]
            id = "base-reasoning"
            name = "Base Reasoning"
            provider_wire = "anthropic"
            context_window = 200000
            max_output_tokens = 32768
            supports_reasoning = true
            supported_efforts = ["low", "medium", "high"]

            [[models]]
            id = "base-plain"
            name = "Base Plain"
            provider_wire = "openai"
            context_window = 64000
            max_output_tokens = 8192
            supports_reasoning = false
        "#})
        .unwrap();

        let alias_a = ModelConfig {
            provider: "relay".to_owned(),
            model: "shared-deployment".to_owned(),
            extends: Some("base-reasoning".to_owned()),
            context_window: Some(128_000),
            max_output_tokens: Some(4_096),
            reasoning_effort: Some(ReasoningEffort::Low),
            pricing: Some(ModelPricing {
                input: 1.0,
                output: 5.0,
                cache_read: 0.0,
                cache_write: 0.0,
            }),
        };
        let alias_b = ModelConfig {
            provider: "relay".to_owned(),
            model: "shared-deployment".to_owned(),
            extends: Some("base-plain".to_owned()),
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
        };
        let alias_unknown = ModelConfig {
            provider: "local".to_owned(),
            model: "completely-unknown".to_owned(),
            extends: None,
            context_window: Some(32_000),
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
        };
        let models = BTreeMap::from([
            ("a".to_owned(), alias_a.clone()),
            ("b".to_owned(), alias_b.clone()),
            ("unknown".to_owned(), alias_unknown.clone()),
        ]);

        catalog.validate_model_configs(&models).unwrap();

        assert_eq!(
            catalog.resolve_for_config(&alias_a).unwrap().id,
            "base-reasoning"
        );
        assert_eq!(
            catalog.resolve_for_config(&alias_b).unwrap().id,
            "base-plain"
        );
        assert_eq!(catalog.resolve_for_config(&alias_unknown), None);
        assert_eq!(catalog.get("shared-deployment"), None);

        let bad_models = BTreeMap::from([(
            "broken".to_owned(),
            ModelConfig {
                provider: "relay".to_owned(),
                model: "broken-wire".to_owned(),
                extends: Some("missing-base".to_owned()),
                context_window: None,
                max_output_tokens: None,
                reasoning_effort: None,
                pricing: None,
            },
        )]);
        assert!(matches!(
            catalog.validate_model_configs(&bad_models).unwrap_err(),
            CatalogError::UnknownBaseModel {
                path: None,
                id,
                extends,
            } if id == "broken-wire" && extends == "missing-base"
        ));
    }

    #[test]
    fn load_layers_applies_four_layer_precedence() {
        let dir = TempDir::new().unwrap();
        let cache_path = dir.path().join("cache.toml");
        let user_path = dir.path().join("user.toml");
        let project_path = dir.path().join("project.toml");

        std::fs::write(
            &cache_path,
            indoc! {r#"
                [[models]]
                id = "acme-pro-1"
                name = "Acme Pro (cache)"
                provider_wire = "openai"
                context_window = 100000
                max_output_tokens = 8192
            "#},
        )
        .unwrap();
        std::fs::write(
            &user_path,
            indoc! {r#"
                [[models]]
                id = "acme-pro-1"
                context_window = 200000

                [[models]]
                id = "acme-user-alias"
                extends = "acme-pro-1"
                max_output_tokens = 16384
            "#},
        )
        .unwrap();
        std::fs::write(
            &project_path,
            indoc! {r#"
                [[models]]
                id = "acme-pro-1"
                name = "Acme Pro (project)"
            "#},
        )
        .unwrap();

        let catalog = ModelCatalog::load_layers(&CatalogSources {
            cache_path: Some(cache_path),
            user_path: Some(user_path),
            project_path: Some(project_path),
        })
        .unwrap();

        let pro = catalog.get("acme-pro-1").unwrap();
        assert_eq!(pro.display_name(), "Acme Pro (project)");
        assert_eq!(pro.context_window, 200_000);
        assert_eq!(pro.max_output_tokens, 8_192);

        let alias = catalog.get("acme-user-alias").unwrap();
        assert_eq!(alias.context_window, 200_000);
        assert_eq!(alias.max_output_tokens, 16_384);

        let missing_cache = dir.path().join("missing-cache.toml");
        let missing_catalog = ModelCatalog::load_layers(&CatalogSources {
            cache_path: Some(missing_cache),
            user_path: None,
            project_path: None,
        })
        .unwrap();
        assert_eq!(missing_catalog, ModelCatalog::builtin());
    }

    #[test]
    fn apply_toml_patches_existing_models_and_rejects_incomplete_new_models() {
        let mut catalog = ModelCatalog::builtin();
        let base = catalog.models().next().unwrap().clone();
        let base_id = &base.id;

        catalog
            .apply_toml(&formatdoc! {r#"
                [[models]]
                id = "{base_id}"
                context_window = 524288
                supported_efforts = ["low", "high"]
                max_attachment_bytes = 20971520
                pricing = {{ input = 1.25, output = 5.0 }}
            "#})
            .unwrap();

        let patched = catalog.get(base_id).unwrap();
        assert_eq!(patched.wire, base.wire);
        assert_eq!(patched.max_output_tokens, base.max_output_tokens);
        assert_eq!(patched.input_modalities, base.input_modalities);
        assert_eq!(patched.context_window, 524_288);
        assert_eq!(
            patched.supported_efforts,
            vec![ReasoningEffort::Low, ReasoningEffort::High]
        );
        assert_eq!(patched.max_attachment_bytes, Some(20_971_520));
        assert_eq!(
            patched.pricing,
            Some(ModelPricing {
                input: 1.25,
                output: 5.0,
                cache_read: 0.0,
                cache_write: 0.0,
            })
        );

        let err = catalog
            .apply_toml(indoc! {r#"
                [[models]]
                id = "unknown-standalone-model"
                max_attachment_bytes = 10485760
            "#})
            .unwrap_err();
        assert!(matches!(
            &err,
            CatalogError::IncompleteModel {
                path: None,
                id,
                missing,
            } if id == "unknown-standalone-model"
                && missing == &["provider_wire", "context_window", "max_output_tokens"]
        ));
    }

    #[test]
    fn load_layers_overlays_embedded_and_synced_cache_models() {
        let dir = TempDir::new().unwrap();
        let cache_path = dir.path().join("cache.toml");
        let user_path = dir.path().join("user.toml");
        let project_path = dir.path().join("project.toml");
        let builtin = ModelCatalog::builtin();
        let embedded_base = builtin.models().next().unwrap().clone();
        let embedded_id = &embedded_base.id;

        std::fs::write(
            &cache_path,
            indoc! {r#"
                [[models]]
                id = "synced-only-model"
                name = "Synced Only"
                provider_wire = "anthropic"
                context_window = 200000
                max_output_tokens = 16384
                supports_reasoning = true
                supported_efforts = ["low", "medium", "high"]
                input_modalities = ["text", "image"]
            "#},
        )
        .unwrap();
        std::fs::write(
            &user_path,
            formatdoc! {r#"
                [[models]]
                id = "{embedded_id}"
                max_attachment_bytes = 15728640
                supported_efforts = ["low", "medium"]

                [[models]]
                id = "synced-only-model"
                max_attachment_bytes = 20971520
                context_window = 300000
            "#},
        )
        .unwrap();
        std::fs::write(
            &project_path,
            formatdoc! {r#"
                [[models]]
                id = "{embedded_id}"
                pricing = {{ input = 2.0, output = 8.0 }}

                [[models]]
                id = "synced-only-model"
                supported_efforts = ["medium", "high"]
                pricing = {{ input = 3.0, output = 15.0, cache_read = 0.3 }}
            "#},
        )
        .unwrap();

        let catalog = ModelCatalog::load_layers(&CatalogSources {
            cache_path: Some(cache_path),
            user_path: Some(user_path),
            project_path: Some(project_path),
        })
        .unwrap();

        let embedded = catalog.get(embedded_id).unwrap();
        assert_eq!(embedded.wire, embedded_base.wire);
        assert_eq!(embedded.context_window, embedded_base.context_window);
        assert_eq!(embedded.max_output_tokens, embedded_base.max_output_tokens);
        assert_eq!(embedded.max_attachment_bytes, Some(15_728_640));
        assert_eq!(
            embedded.supported_efforts,
            vec![ReasoningEffort::Low, ReasoningEffort::Medium]
        );
        assert_eq!(
            embedded.pricing,
            Some(ModelPricing {
                input: 2.0,
                output: 8.0,
                cache_read: 0.0,
                cache_write: 0.0,
            })
        );

        let synced = catalog.get("synced-only-model").unwrap();
        assert_eq!(synced.display_name(), "Synced Only");
        assert_eq!(synced.wire, ProviderWire::Anthropic);
        assert_eq!(synced.context_window, 300_000);
        assert_eq!(synced.max_output_tokens, 16_384);
        assert!(synced.supports_reasoning);
        assert_eq!(
            synced.supported_efforts,
            vec![ReasoningEffort::Medium, ReasoningEffort::High]
        );
        assert_eq!(
            synced.input_modalities,
            vec![InputModality::Text, InputModality::Image]
        );
        assert_eq!(synced.max_attachment_bytes, Some(20_971_520));
        assert_eq!(
            synced.pricing,
            Some(ModelPricing {
                input: 3.0,
                output: 15.0,
                cache_read: 0.3,
                cache_write: 0.0,
            })
        );
    }

    #[test]
    fn load_layers_rejects_incomplete_brand_new_model() {
        let dir = TempDir::new().unwrap();
        let cache_path = dir.path().join("cache.toml");
        let user_path = dir.path().join("incomplete-user.toml");

        std::fs::write(
            &cache_path,
            indoc! {r#"
                [[models]]
                id = "synced-only-model"
                provider_wire = "anthropic"
                context_window = 200000
                max_output_tokens = 16384
            "#},
        )
        .unwrap();
        std::fs::write(
            &user_path,
            indoc! {r#"
                [[models]]
                id = "brand-new-model"
                max_attachment_bytes = 10485760
            "#},
        )
        .unwrap();

        let err = ModelCatalog::load_layers(&CatalogSources {
            cache_path: Some(cache_path),
            user_path: Some(user_path.clone()),
            project_path: None,
        })
        .unwrap_err();
        assert!(matches!(
            &err,
            CatalogError::IncompleteModel {
                path: Some(path),
                id,
                missing,
            } if path == &user_path
                && id == "brand-new-model"
                && missing == &["provider_wire", "context_window", "max_output_tokens"]
        ));
    }

    #[test]
    fn clamp_reasoning_effort_handles_non_reasoning_and_supported_efforts() {
        let base = crate::test_support::test_catalog_model(vec![InputModality::Text], None);

        let non_reasoning = CatalogModel {
            id: "my-local-model".to_owned(),
            context_window: 32_768,
            supports_reasoning: false,
            supported_efforts: vec![ReasoningEffort::Low],
            ..base.clone()
        };
        assert_eq!(non_reasoning.display_name(), "my-local-model");
        assert_eq!(
            non_reasoning.clamp_reasoning_effort(ReasoningEffort::High),
            None
        );

        let unconstrained = CatalogModel {
            id: "my-reasoning-model".to_owned(),
            name: Some("My Reasoning Model".to_owned()),
            max_output_tokens: 16_384,
            supports_reasoning: true,
            ..base.clone()
        };
        assert_eq!(unconstrained.display_name(), "My Reasoning Model");
        assert_eq!(
            unconstrained.clamp_reasoning_effort(ReasoningEffort::Xhigh),
            Some(ReasoningEffort::Xhigh)
        );

        let bounded_unsorted = CatalogModel {
            id: "my-bounded-model".to_owned(),
            max_output_tokens: 16_384,
            supports_reasoning: true,
            supported_efforts: vec![ReasoningEffort::High, ReasoningEffort::Low],
            ..base
        };
        let clamp_cases = [
            (ReasoningEffort::High, ReasoningEffort::High),
            (ReasoningEffort::Xhigh, ReasoningEffort::High),
            (ReasoningEffort::Max, ReasoningEffort::High),
            (ReasoningEffort::Medium, ReasoningEffort::Low),
            (ReasoningEffort::Off, ReasoningEffort::Low),
        ];
        for (requested, expected) in clamp_cases {
            assert_eq!(
                bounded_unsorted.clamp_reasoning_effort(requested),
                Some(expected),
                "requested {requested:?}"
            );
        }
    }

    #[test]
    fn catalog_clamp_reasoning_effort_passes_through_unknown_and_none() {
        let catalog = ModelCatalog::from_toml(indoc! {r#"
            [[models]]
            id = "my-local-model"
            provider_wire = "openai"
            context_window = 32768
            max_output_tokens = 4096
            supports_reasoning = false
        "#})
        .unwrap();

        assert_eq!(catalog.clamp_reasoning_effort("my-local-model", None), None);
        assert_eq!(
            catalog.clamp_reasoning_effort("my-local-model", Some(ReasoningEffort::High)),
            None
        );
        assert_eq!(
            catalog.clamp_reasoning_effort("unknown-model", Some(ReasoningEffort::Xhigh)),
            Some(ReasoningEffort::Xhigh)
        );
    }

    #[test]
    fn supported_efforts_handles_non_reasoning_unconstrained_bounded_and_unknown() {
        let catalog = ModelCatalog::from_toml(indoc! {r#"
            [[models]]
            id = "plain-model"
            provider_wire = "openai"
            context_window = 32768
            max_output_tokens = 4096
            supports_reasoning = false

            [[models]]
            id = "open-reasoning"
            provider_wire = "openai"
            context_window = 128000
            max_output_tokens = 16384
            supports_reasoning = true

            [[models]]
            id = "bounded-reasoning"
            provider_wire = "anthropic"
            context_window = 200000
            max_output_tokens = 32768
            supports_reasoning = true
            supported_efforts = ["high", "low", "high", "medium"]
        "#})
        .unwrap();

        assert_eq!(
            catalog.supported_efforts("plain-model"),
            Vec::<ReasoningEffort>::new()
        );
        assert_eq!(
            catalog.supported_efforts("open-reasoning"),
            ReasoningEffort::ALL
        );
        assert_eq!(
            catalog.supported_efforts("bounded-reasoning"),
            vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
            ]
        );
        assert_eq!(
            catalog.supported_efforts("unknown-model"),
            ReasoningEffort::ALL
        );
    }

    #[test]
    fn input_modalities_default_and_supports_media_type() {
        let catalog = ModelCatalog::from_toml(indoc! {r#"
            [[models]]
            id = "text-only"
            provider_wire = "openai"
            context_window = 32768
            max_output_tokens = 4096

            [[models]]
            id = "full-multimodal"
            provider_wire = "google"
            context_window = 1048576
            max_output_tokens = 65536
            input_modalities = ["text", "image", "pdf", "audio", "video"]
            max_attachment_bytes = 20971520
        "#})
        .unwrap();

        let text_only = catalog.get("text-only").unwrap();
        assert_eq!(text_only.input_modalities, vec![InputModality::Text]);
        assert_eq!(text_only.max_attachment_bytes, None);
        assert!(text_only.supports_media_type("text/plain"));
        assert!(text_only.supports_media_type("TEXT/MARKDOWN; charset=utf-8"));
        assert!(text_only.supports_media_type("application/json"));
        assert!(text_only.supports_media_type("application/xml; charset=utf-8"));
        assert!(!text_only.supports_media_type("text/"));
        assert!(!text_only.supports_media_type("image/png"));
        assert!(!text_only.supports_media_type("application/pdf"));

        let multimodal = catalog.get("full-multimodal").unwrap();
        assert_eq!(multimodal.max_attachment_bytes, Some(20_971_520));
        assert!(multimodal.supports_media_type("text/plain"));
        assert!(multimodal.supports_media_type("image/jpeg"));
        assert!(!multimodal.supports_media_type("image/"));
        assert!(!multimodal.supports_media_type("text"));
        assert!(multimodal.supports_media_type("application/pdf"));
        assert!(multimodal.supports_media_type("audio/mpeg"));
        assert!(multimodal.supports_media_type("video/mp4"));
        assert!(!multimodal.supports_media_type("application/octet-stream"));
    }

    #[test]
    fn pricing_parsing_defaults_normalization_and_validation() {
        let catalog = ModelCatalog::from_toml(indoc! {r#"
            [[models]]
            id = "basic-priced"
            provider_wire = "openai"
            context_window = 128000
            max_output_tokens = 16384

            [models.pricing]
            input = -0.0
            output = 12.5

            [[models]]
            id = "full-priced"
            provider_wire = "anthropic"
            context_window = 200000
            max_output_tokens = 8192
            pricing = { input = 3.0, output = 15.0, cache_read = 0.3, cache_write = 3.75 }
        "#})
        .unwrap();

        let basic = catalog.get("basic-priced").unwrap();
        let basic_pricing = basic.pricing.expect("basic pricing parsed");
        assert_eq!(basic_pricing.input.to_bits(), 0.0_f64.to_bits());
        assert_eq!(basic_pricing.output, 12.5);
        assert_eq!(basic_pricing.cache_read, 0.0);
        assert_eq!(basic_pricing.cache_write, 0.0);
        assert!(basic_pricing.is_valid());
        let serialized_basic = toml::to_string(&basic_pricing).unwrap();
        assert!(!serialized_basic.contains("cache_read"));
        assert!(!serialized_basic.contains("cache_write"));

        let full = catalog.get("full-priced").unwrap();
        let full_pricing = full.pricing.expect("full pricing parsed");
        assert_eq!(full_pricing.input, 3.0);
        assert_eq!(full_pricing.output, 15.0);
        assert_eq!(full_pricing.cache_read, 0.3);
        assert_eq!(full_pricing.cache_write, 3.75);

        let invalid_cases = [
            "pricing = { input = -1.0, output = 2.0 }",
            "pricing = { input = 1.0, output = -0.01 }",
            "pricing = { input = 1.0, output = 2.0, cache_read = -0.1 }",
            "pricing = { input = 1.0, output = 2.0, cache_write = -0.1 }",
            "pricing = { input = nan, output = 2.0 }",
            "pricing = { input = 1.0, output = inf }",
            "pricing = { input = 1.0, output = 2.0, extra = 3.0 }",
        ];
        for case in invalid_cases {
            let raw = formatdoc! {r#"
                [[models]]
                id = "bad-pricing"
                provider_wire = "openai"
                context_window = 32768
                max_output_tokens = 4096
                {case}
            "#};
            assert!(
                ModelCatalog::from_toml(&raw).is_err(),
                "expected pricing error for: {case}"
            );
        }
    }

    #[test]
    fn estimate_cost_micros_handles_cache_rounding_zero_invalid_and_overflow() {
        let pricing = ModelPricing {
            input: 3.0,
            output: 15.0,
            cache_read: 0.3,
            cache_write: 3.75,
        };
        let usage = Usage {
            input_tokens: 1_000,
            output_tokens: 500,
            reasoning_tokens: 200,
            cache_read_tokens: 4_000,
            cache_write_tokens: 100,
        };
        assert_eq!(pricing.estimate_cost_micros(&usage), Some(12_075));

        let rounding_pricing = ModelPricing {
            input: 0.15,
            output: 0.6,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        let rounding_usage = Usage {
            input_tokens: 3,
            output_tokens: 1,
            ..Usage::default()
        };
        assert_eq!(
            rounding_pricing.estimate_cost_micros(&rounding_usage),
            Some(1)
        );

        let zero_pricing = ModelPricing {
            input: 0.0,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        assert_eq!(zero_pricing.estimate_cost_micros(&usage), Some(0));

        let overflow_pricing = ModelPricing {
            input: 1e12,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        let huge_usage = Usage {
            input_tokens: u64::MAX,
            ..Usage::default()
        };
        assert_eq!(
            overflow_pricing.estimate_cost_micros(&huge_usage),
            Some(i64::MAX)
        );

        let invalid_pricing = ModelPricing {
            input: -1.0,
            output: 2.0,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        assert!(!invalid_pricing.is_valid());
        assert_eq!(invalid_pricing.estimate_cost_micros(&usage), None);

        let mut model = crate::test_support::test_catalog_model(vec![InputModality::Text], None);
        assert_eq!(model.estimate_cost_micros(&usage), None);
        model.pricing = Some(pricing);
        assert_eq!(model.estimate_cost_micros(&usage), Some(12_075));
    }

    #[test]
    fn get_falls_back_to_longest_slash_suffix_and_prefers_exact_match() {
        let catalog = ModelCatalog::from_toml(indoc! {r#"
            [[models]]
            id = "base-model"
            provider_wire = "openai"
            context_window = 128000
            max_output_tokens = 8192

            [[models]]
            id = "vendor/base-model"
            provider_wire = "openai"
            context_window = 256000
            max_output_tokens = 16384

            [[models]]
            id = "relay/vendor/base-model"
            provider_wire = "openai"
            context_window = 512000
            max_output_tokens = 32768
        "#})
        .unwrap();

        assert_eq!(
            catalog
                .get("relay/vendor/base-model")
                .unwrap()
                .context_window,
            512_000
        );
        assert_eq!(
            catalog.get("other-relay/vendor/base-model").unwrap().id,
            "vendor/base-model"
        );
        assert_eq!(
            catalog
                .get("other-relay/other-vendor/base-model")
                .unwrap()
                .id,
            "base-model"
        );
        assert_eq!(catalog.get("other-relay/unknown-model"), None);
        assert_eq!(catalog.get("base-model/"), None);
        assert_eq!(catalog.get("/base-model"), None);
        assert_eq!(catalog.get("relay//base-model"), None);
        assert_eq!(catalog.get("/"), None);
        assert_eq!(catalog.get(""), None);
    }

    #[test]
    fn resolve_metadata_for_config_merges_overrides_extends_and_clamps_effort() {
        let catalog = ModelCatalog::from_toml(indoc! {r#"
            [[models]]
            id = "base-reasoning"
            name = "Base Reasoning"
            provider_wire = "anthropic"
            context_window = 200000
            max_output_tokens = 32768
            supports_reasoning = true
            supported_efforts = ["low", "medium"]

            [models.pricing]
            input = 3.0
            output = 15.0
        "#})
        .unwrap();

        let override_pricing = ModelPricing {
            input: 1.5,
            output: 6.0,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        let cfg = ModelConfig {
            provider: "relay".to_owned(),
            model: "corp/custom-alias".to_owned(),
            extends: Some("base-reasoning".to_owned()),
            context_window: Some(150_000),
            max_output_tokens: None,
            reasoning_effort: Some(ReasoningEffort::Xhigh),
            pricing: Some(override_pricing),
        };

        let overridden = catalog.resolve_metadata_for_config(&cfg, Some(ReasoningEffort::Low));
        assert_eq!(overridden.display_name.as_deref(), Some("Base Reasoning"));
        assert_eq!(overridden.pricing, Some(override_pricing));
        assert_eq!(overridden.context_window, Some(150_000));
        assert_eq!(overridden.max_output_tokens, Some(32_768));
        assert_eq!(overridden.reasoning_effort, Some(ReasoningEffort::Low));
        assert_eq!(
            overridden.catalog_model.as_ref().map(|m| m.id.as_str()),
            Some("base-reasoning")
        );

        let fallback_effort = catalog.resolve_metadata_for_config(&cfg, None);
        assert_eq!(
            fallback_effort.reasoning_effort,
            Some(ReasoningEffort::Medium)
        );

        let uncataloged_cfg = ModelConfig {
            provider: "local".to_owned(),
            model: "unknown-local-model".to_owned(),
            extends: None,
            context_window: Some(64_000),
            max_output_tokens: Some(4_096),
            reasoning_effort: Some(ReasoningEffort::High),
            pricing: None,
        };
        let uncataloged = catalog.resolve_metadata_for_config(&uncataloged_cfg, None);
        assert_eq!(
            uncataloged,
            ResolvedModelMetadata {
                display_name: None,
                pricing: None,
                context_window: Some(64_000),
                max_output_tokens: Some(4_096),
                reasoning_effort: Some(ReasoningEffort::High),
                catalog_model: None,
            }
        );
    }

    #[test]
    fn resolve_metadata_for_id_resolves_catalog_and_passes_through_unknown() {
        let catalog = ModelCatalog::from_toml(indoc! {r#"
            [[models]]
            id = "bounded-model"
            name = "Bounded Model"
            provider_wire = "openai"
            context_window = 128000
            max_output_tokens = 16384
            supports_reasoning = true
            supported_efforts = ["low", "medium"]

            [models.pricing]
            input = 2.0
            output = 8.0
        "#})
        .unwrap();

        let known = catalog.resolve_metadata_for_id("bounded-model", Some(ReasoningEffort::Max));
        assert_eq!(known.display_name.as_deref(), Some("Bounded Model"));
        assert_eq!(
            known.pricing,
            Some(ModelPricing {
                input: 2.0,
                output: 8.0,
                cache_read: 0.0,
                cache_write: 0.0,
            })
        );
        assert_eq!(known.context_window, Some(128_000));
        assert_eq!(known.max_output_tokens, Some(16_384));
        assert_eq!(known.reasoning_effort, Some(ReasoningEffort::Medium));
        assert_eq!(
            known.catalog_model.as_ref().map(|m| m.id.as_str()),
            Some("bounded-model")
        );

        let unknown = catalog.resolve_metadata_for_id("unknown-model", Some(ReasoningEffort::Max));
        assert_eq!(
            unknown,
            ResolvedModelMetadata {
                display_name: None,
                pricing: None,
                context_window: None,
                max_output_tokens: None,
                reasoning_effort: Some(ReasoningEffort::Max),
                catalog_model: None,
            }
        );
    }
}
