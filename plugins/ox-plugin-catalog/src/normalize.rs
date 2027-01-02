//! Catalog model normalization, deterministic TOML serialization, and layer reading.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use ox_protocol::plugin::InputModality;
use ox_sys::fs::read_optional;
use serde::{Deserialize, Serialize};

use crate::config::WireKind;

const CANONICAL_MODALITIES: &[InputModality] = &[
    InputModality::Text,
    InputModality::Image,
    InputModality::Pdf,
    InputModality::Audio,
    InputModality::Video,
];

/// Per-model token pricing rates in USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PricingEntry {
    pub(crate) input: f64,
    pub(crate) output: f64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) cache_read: f64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) cache_write: f64,
}

/// Normalized catalog entry matching `ox-core`'s `[[models]]` TOML schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NormalizedModel {
    pub(crate) id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    #[serde(rename = "provider_wire")]
    pub(crate) wire: WireKind,
    pub(crate) context_window: u32,
    pub(crate) max_output_tokens: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) supports_reasoning: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) supported_efforts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) input_modalities: Vec<InputModality>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_attachment_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pricing: Option<PricingEntry>,
}

impl NormalizedModel {
    pub(crate) fn display_name(&self) -> &str {
        self.name
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.id)
    }

    pub(crate) fn effective_modalities(&self) -> &[InputModality] {
        if self.input_modalities.is_empty() {
            &[InputModality::Text]
        } else {
            &self.input_modalities
        }
    }
}

/// Merged models and any partial overrides skipped due to missing base entries.
#[derive(Debug, Default)]
pub(crate) struct LoadedCatalogLayers {
    pub(crate) models: BTreeMap<String, NormalizedModel>,
    pub(crate) skipped_overrides: Vec<String>,
}

#[derive(Debug, Serialize)]
struct CatalogTomlFile<'a> {
    models: Vec<&'a NormalizedModel>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLayerCatalog {
    #[serde(default)]
    models: Vec<RawLayerModel>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLayerModel {
    id: String,
    extends: Option<String>,
    name: Option<String>,
    #[serde(rename = "provider_wire")]
    wire: Option<WireKind>,
    context_window: Option<u32>,
    max_output_tokens: Option<u32>,
    supports_reasoning: Option<bool>,
    supported_efforts: Option<Vec<String>>,
    input_modalities: Option<Vec<InputModality>>,
    max_attachment_bytes: Option<u64>,
    pricing: Option<PricingEntry>,
}

/// Returns the lowercase wire label for an [`InputModality`].
pub(crate) const fn modality_label(modality: InputModality) -> &'static str {
    match modality {
        InputModality::Text => "text",
        InputModality::Image => "image",
        InputModality::Pdf => "pdf",
        InputModality::Audio => "audio",
        InputModality::Video => "video",
    }
}

/// Canonicalizes raw modality names into `ox`'s supported set in deterministic order.
pub(crate) fn canonicalize_input_modalities(raw: &[String]) -> Vec<InputModality> {
    let mut result = Vec::with_capacity(CANONICAL_MODALITIES.len());
    for &modality in CANONICAL_MODALITIES {
        let label = modality_label(modality);
        if raw.iter().any(|item| item.eq_ignore_ascii_case(label)) {
            result.push(modality);
        }
    }
    if result.is_empty() {
        return vec![InputModality::Text];
    }
    result
}

/// Validates and normalizes USD-per-1M-token pricing rates.
pub(crate) fn normalize_pricing(
    input: Option<f64>,
    output: Option<f64>,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
) -> Option<PricingEntry> {
    let input = valid_rate(input?)?;
    let output = valid_rate(output?)?;
    let cache_read = cache_read.and_then(valid_rate).unwrap_or(0.0);
    let cache_write = cache_write.and_then(valid_rate).unwrap_or(0.0);
    Some(PricingEntry {
        input,
        output,
        cache_read,
        cache_write,
    })
}

/// Clamps raw context and output limits into valid `u32` catalog bounds, returning `None` when
/// either limit is zero.
pub(crate) fn clamp_token_limits(context: u64, output: u64) -> Option<(u32, u32)> {
    if context == 0 || output == 0 {
        return None;
    }
    let context_window = u32::try_from(context).unwrap_or(u32::MAX);
    let max_output_tokens =
        u32::try_from(output.min(u64::from(context_window))).unwrap_or(context_window);
    Some((context_window, max_output_tokens))
}

/// Serializes normalized models into deterministic sorted TOML with a generated header comment.
pub(crate) fn render_catalog_toml(
    models: &BTreeMap<String, NormalizedModel>,
    synced_at: &str,
) -> std::result::Result<String, toml::ser::Error> {
    let header = format!(
        "# Generated by ox-plugin-catalog. Do not edit manually.\n# Last synced at: {synced_at}\n"
    );
    if models.is_empty() {
        return Ok(header);
    }
    let doc = CatalogTomlFile {
        models: models.values().collect(),
    };
    let body = toml::to_string_pretty(&doc)?;
    Ok(format!("{header}\n{body}"))
}

/// Loads and merges catalog TOML layers from optional cache, user, and trusted project paths.
pub(crate) fn load_merged_layers(
    cache_path: Option<&Path>,
    user_path: Option<&Path>,
    project_path: Option<&Path>,
) -> Result<LoadedCatalogLayers> {
    let mut loaded = LoadedCatalogLayers::default();
    for path in [cache_path, user_path, project_path].into_iter().flatten() {
        let Some(raw) = read_optional(path)? else {
            continue;
        };
        let skipped = apply_layer_toml(&mut loaded.models, &raw)?;
        loaded.skipped_overrides.extend(skipped);
    }
    Ok(loaded)
}

/// Applies a TOML catalog layer into `models`, supporting `extends` and in-place field patches.
///
/// Returns IDs of partial overlay entries skipped because their base model was not present.
pub(crate) fn apply_layer_toml(
    models: &mut BTreeMap<String, NormalizedModel>,
    input: &str,
) -> Result<Vec<String>> {
    let raw: RawLayerCatalog = toml::from_str(input)?;
    let mut skipped = Vec::new();
    for overlay in raw.models {
        let base = if let Some(extends) = overlay.extends.as_deref() {
            lookup_model(models, extends).cloned()
        } else {
            lookup_model(models, &overlay.id).cloned()
        };

        let mut entry = if let Some(existing) = base {
            existing
        } else {
            let (Some(wire), Some(context_window), Some(max_output_tokens)) = (
                overlay.wire,
                overlay.context_window,
                overlay.max_output_tokens,
            ) else {
                skipped.push(overlay.id);
                continue;
            };
            NormalizedModel {
                id: overlay.id.clone(),
                name: None,
                wire,
                context_window,
                max_output_tokens,
                supports_reasoning: false,
                supported_efforts: Vec::new(),
                input_modalities: vec![InputModality::Text],
                max_attachment_bytes: None,
                pricing: None,
            }
        };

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
        models.insert(entry.id.clone(), entry);
    }
    Ok(skipped)
}

/// Looks up a model by exact ID, falling back to the longest matching slash-separated suffix.
pub(crate) fn lookup_model<'a>(
    models: &'a BTreeMap<String, NormalizedModel>,
    id: &str,
) -> Option<&'a NormalizedModel> {
    if let Some(model) = models.get(id) {
        return Some(model);
    }
    let mut rest = id;
    while let Some((prefix, suffix)) = rest.split_once('/') {
        if prefix.is_empty() || suffix.is_empty() {
            break;
        }
        if let Some(model) = models.get(suffix) {
            return Some(model);
        }
        rest = suffix;
    }
    None
}

fn valid_rate(value: f64) -> Option<f64> {
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    Some(if value == 0.0 { 0.0 } else { value })
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if passes field values by reference"
)]
fn is_zero(value: &f64) -> bool {
    *value == 0.0
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

    #[test]
    fn canonicalize_modalities_preserves_canonical_order_and_deduplicates() {
        let input = vec![
            "VIDEO".to_owned(),
            "image".to_owned(),
            "unknown".to_owned(),
            "text".to_owned(),
            "image".to_owned(),
            "pdf".to_owned(),
        ];
        assert_eq!(
            canonicalize_input_modalities(&input),
            vec![
                InputModality::Text,
                InputModality::Image,
                InputModality::Pdf,
                InputModality::Video,
            ]
        );
        assert_eq!(
            canonicalize_input_modalities(&[]),
            vec![InputModality::Text]
        );
    }

    #[test]
    fn normalize_pricing_rejects_negative_or_non_finite_rates() {
        assert_eq!(normalize_pricing(Some(-1.0), Some(2.0), None, None), None);
        assert_eq!(
            normalize_pricing(Some(f64::NAN), Some(2.0), None, None),
            None
        );
        assert_eq!(
            normalize_pricing(Some(1.5), Some(6.0), Some(0.15), Some(-0.5)),
            Some(PricingEntry {
                input: 1.5,
                output: 6.0,
                cache_read: 0.15,
                cache_write: 0.0,
            })
        );
    }

    #[test]
    fn clamp_token_limits_rejects_zero_and_caps_output_to_context() {
        assert_eq!(clamp_token_limits(0, 100), None);
        assert_eq!(clamp_token_limits(100, 0), None);
        assert_eq!(
            clamp_token_limits(100_000, 200_000),
            Some((100_000, 100_000))
        );
        assert_eq!(
            clamp_token_limits(u64::MAX, 65_536),
            Some((u32::MAX, 65_536))
        );
    }

    #[test]
    fn render_catalog_toml_is_deterministic_and_round_trips() {
        let mut models = BTreeMap::new();
        models.insert(
            "nova-mini-2".to_owned(),
            NormalizedModel {
                id: "nova-mini-2".to_owned(),
                name: Some("Nova Mini 2".to_owned()),
                wire: WireKind::Google,
                context_window: 1_048_576,
                max_output_tokens: 65_536,
                supports_reasoning: false,
                supported_efforts: Vec::new(),
                input_modalities: vec![InputModality::Text, InputModality::Image],
                max_attachment_bytes: None,
                pricing: None,
            },
        );
        models.insert(
            "acme-pro-1".to_owned(),
            NormalizedModel {
                id: "acme-pro-1".to_owned(),
                name: Some("Acme Pro 1".to_owned()),
                wire: WireKind::Anthropic,
                context_window: 200_000,
                max_output_tokens: 32_768,
                supports_reasoning: true,
                supported_efforts: Vec::new(),
                input_modalities: vec![
                    InputModality::Text,
                    InputModality::Image,
                    InputModality::Pdf,
                ],
                max_attachment_bytes: None,
                pricing: Some(PricingEntry {
                    input: 3.0,
                    output: 15.0,
                    cache_read: 0.3,
                    cache_write: 0.0,
                }),
            },
        );

        let rendered = render_catalog_toml(&models, "2027-01-01T00:00:00Z").unwrap();
        assert!(!rendered.contains(';'));
        assert!(rendered.find("acme-pro-1").unwrap() < rendered.find("nova-mini-2").unwrap());
        assert!(!rendered.contains("supported_efforts"));
        assert!(!rendered.contains("cache_write"));

        let mut parsed = BTreeMap::new();
        let skipped = apply_layer_toml(&mut parsed, &rendered).unwrap();
        assert_eq!(skipped, Vec::<String>::new());
        assert_eq!(parsed, models);
    }

    #[test]
    fn apply_layer_toml_and_lookup_model_support_extends_suffix_and_report_skipped() {
        let mut models = BTreeMap::new();
        let skipped = apply_layer_toml(
            &mut models,
            indoc! {r#"
                [[models]]
                id = "acme-pro-1"
                name = "Acme Pro 1"
                provider_wire = "anthropic"
                context_window = 200000
                max_output_tokens = 32768

                [[models]]
                id = "corp/acme-custom"
                extends = "acme-pro-1"
                context_window = 500000

                [[models]]
                id = "orphan-override"
                extends = "missing-base"
                context_window = 64000
            "#},
        )
        .unwrap();

        assert_eq!(skipped, vec!["orphan-override".to_owned()]);
        assert_eq!(models["corp/acme-custom"].context_window, 500_000);
        assert_eq!(models["corp/acme-custom"].max_output_tokens, 32_768);
        assert_eq!(
            lookup_model(&models, "gateway/acme-pro-1").map(|m| m.id.as_str()),
            Some("acme-pro-1")
        );
        assert_eq!(lookup_model(&models, "/acme-pro-1"), None);
    }
}
