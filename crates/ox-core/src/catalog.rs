//! Data-driven model catalog and tier profile resolution.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::ProviderWire;

const BUILTIN_CATALOG_TOML: &str = include_str!("../catalog/models.toml");

/// Errors produced while loading or querying a model catalog.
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
    #[error("failed to parse model catalog: {0}")]
    Toml(#[from] toml::de::Error),
    /// Tier name did not match any known [`ModelTier`].
    #[error("unknown model tier `{0}` (expected `flagship`, `standard`, or `mini`)")]
    UnknownTier(String),
}

/// Capability and cost tier assigned to a catalog model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelTier {
    /// Highest-capability frontier model for complex tasks.
    Flagship,
    /// Balanced general-purpose model for everyday coding.
    Standard,
    /// Fast, low-cost model for lightweight or high-volume tasks.
    Mini,
}

impl ModelTier {
    /// Returns the canonical lowercase name for this tier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Flagship => "flagship",
            Self::Standard => "standard",
            Self::Mini => "mini",
        }
    }
}

impl fmt::Display for ModelTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ModelTier {
    type Err = CatalogError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "flagship" => Ok(Self::Flagship),
            "standard" => Ok(Self::Standard),
            "mini" => Ok(Self::Mini),
            other => Err(CatalogError::UnknownTier(other.to_owned())),
        }
    }
}

/// Metadata for a single model in a [`ModelCatalog`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogModel {
    /// Unique wire model identifier (for example `gemini-4-hydrogen`).
    pub id: String,
    /// Provider wire protocol used to talk to this model.
    #[serde(rename = "provider_wire")]
    pub wire: ProviderWire,
    /// Maximum input context window in tokens.
    pub context_window: u32,
    /// Maximum output tokens per response.
    pub max_output_tokens: u32,
    /// Whether the model supports explicit reasoning effort controls.
    #[serde(default)]
    pub supports_reasoning: bool,
    /// Profile tier assigned to this model.
    pub tier: ModelTier,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCatalog {
    #[serde(default)]
    models: Vec<CatalogModel>,
}

/// Collection of [`CatalogModel`] entries keyed by model identifier.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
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
        let raw: RawCatalog = toml::from_str(input)?;
        let mut models = BTreeMap::new();
        for model in raw.models {
            models.insert(model.id.clone(), model);
        }
        Ok(Self { models })
    }

    /// Reads and parses a [`ModelCatalog`] from a TOML file on disk.
    pub fn load_file(path: impl AsRef<Path>) -> Result<Self, CatalogError> {
        let path = path.as_ref();
        let raw = std::fs::read_to_string(path).map_err(|source| CatalogError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml(&raw)
    }

    /// Merges another catalog into `self`, overriding entries with matching IDs.
    pub fn merge(&mut self, other: Self) {
        self.models.extend(other.models);
    }

    /// Looks up a model by its identifier.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&CatalogModel> {
        self.models.get(id)
    }

    /// Iterates over all models in deterministic ID order.
    pub fn models(&self) -> impl Iterator<Item = &CatalogModel> {
        self.models.values()
    }

    /// Returns all models assigned to the given tier in deterministic ID order.
    #[must_use]
    pub fn by_tier(&self, tier: ModelTier) -> Vec<&CatalogModel> {
        self.models
            .values()
            .filter(|model| model.tier == tier)
            .collect()
    }

    /// Resolves a [`ModelTier`] to a [`CatalogModel`].
    ///
    /// When `overrides` contains an entry for `tier.as_str()`, that model ID is looked up directly
    /// in this catalog. Otherwise, the first catalog entry matching `tier` is returned.
    #[must_use]
    pub fn resolve_tier(
        &self,
        tier: ModelTier,
        overrides: &BTreeMap<String, String>,
    ) -> Option<&CatalogModel> {
        if let Some(override_id) = overrides.get(tier.as_str()) {
            return self.get(override_id);
        }
        self.models.values().find(|model| model.tier == tier)
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use tempfile::NamedTempFile;

    use super::*;

    #[test]
    fn model_tier_display_and_from_str_roundtrip() {
        for (tier, name) in [
            (ModelTier::Flagship, "flagship"),
            (ModelTier::Standard, "standard"),
            (ModelTier::Mini, "mini"),
        ] {
            assert_eq!(tier.as_str(), name);
            assert_eq!(tier.to_string(), name);
            assert_eq!(name.parse::<ModelTier>().unwrap(), tier);
        }

        let err = "ultra".parse::<ModelTier>().unwrap_err();
        assert!(matches!(err, CatalogError::UnknownTier(s) if s == "ultra"));
    }

    #[test]
    fn builtin_catalog_loads_expected_models_and_tiers() {
        let catalog = ModelCatalog::builtin();

        let hydrogen = catalog.get("gemini-4-hydrogen").unwrap();
        assert_eq!(hydrogen.wire, ProviderWire::Google);
        assert_eq!(hydrogen.tier, ModelTier::Flagship);
        assert!(hydrogen.supports_reasoning);

        let gpt = catalog.get("gpt-6.2").unwrap();
        assert_eq!(gpt.wire, ProviderWire::OpenAi);
        assert_eq!(gpt.tier, ModelTier::Flagship);

        let sonnet = catalog.get("claude-sonnet-5-5").unwrap();
        assert_eq!(sonnet.wire, ProviderWire::Anthropic);
        assert_eq!(sonnet.tier, ModelTier::Standard);

        assert_eq!(catalog.by_tier(ModelTier::Flagship).len(), 3);
        assert_eq!(catalog.by_tier(ModelTier::Standard).len(), 2);
        assert_eq!(catalog.by_tier(ModelTier::Mini).len(), 3);
        assert_eq!(catalog.models().count(), 8);
    }

    #[test]
    fn from_toml_parses_and_rejects_unknown_fields() {
        let raw = indoc! {r#"
            [[models]]
            id = "custom-model"
            provider_wire = "openai"
            context_window = 128000
            max_output_tokens = 16384
            tier = "standard"
        "#};

        let catalog = ModelCatalog::from_toml(raw).unwrap();
        let model = catalog.get("custom-model").unwrap();
        assert_eq!(model.wire, ProviderWire::OpenAi);
        assert_eq!(model.context_window, 128_000);
        assert_eq!(model.max_output_tokens, 16_384);
        assert!(!model.supports_reasoning);
        assert_eq!(model.tier, ModelTier::Standard);

        let bad = indoc! {r#"
            [[models]]
            id = "bad"
            provider_wire = "google"
            context_window = 1000
            max_output_tokens = 500
            tier = "mini"
            unknown_key = true
        "#};
        assert!(matches!(
            ModelCatalog::from_toml(bad).unwrap_err(),
            CatalogError::Toml(_)
        ));
    }

    #[test]
    fn load_file_reads_disk_and_reports_io_error() {
        let file = NamedTempFile::new().unwrap();
        let raw = indoc! {r#"
            [[models]]
            id = "local-mini"
            provider_wire = "openai"
            context_window = 64000
            max_output_tokens = 8192
            supports_reasoning = false
            tier = "mini"
        "#};
        std::fs::write(file.path(), raw).unwrap();

        let catalog = ModelCatalog::load_file(file.path()).unwrap();
        assert_eq!(catalog.get("local-mini").unwrap().tier, ModelTier::Mini);

        let err = ModelCatalog::load_file("/nonexistent/ox/models.toml").unwrap_err();
        assert!(matches!(err, CatalogError::Io { .. }));
    }

    #[test]
    fn merge_overrides_existing_entries_and_adds_new_ones() {
        let mut catalog = ModelCatalog::builtin();
        let overlay = ModelCatalog::from_toml(indoc! {r#"
            [[models]]
            id = "gemini-4-hydrogen"
            provider_wire = "google"
            context_window = 2097152
            max_output_tokens = 131072
            supports_reasoning = true
            tier = "flagship"

            [[models]]
            id = "local-standard"
            provider_wire = "openai"
            context_window = 131072
            max_output_tokens = 16384
            supports_reasoning = true
            tier = "standard"
        "#})
        .unwrap();

        catalog.merge(overlay);

        assert_eq!(
            catalog.get("gemini-4-hydrogen").unwrap().context_window,
            2_097_152
        );
        assert_eq!(
            catalog.get("local-standard").unwrap().wire,
            ProviderWire::OpenAi
        );
    }

    #[test]
    fn resolve_tier_honors_overrides_and_falls_back_to_tier_default() {
        let catalog = ModelCatalog::builtin();
        let empty = BTreeMap::new();

        let default_flagship = catalog.resolve_tier(ModelTier::Flagship, &empty).unwrap();
        assert_eq!(default_flagship.tier, ModelTier::Flagship);

        let mut overrides = BTreeMap::new();
        overrides.insert("flagship".into(), "gpt-6.2".into());
        let chosen = catalog
            .resolve_tier(ModelTier::Flagship, &overrides)
            .unwrap();
        assert_eq!(chosen.id, "gpt-6.2");

        overrides.insert("mini".into(), "missing-model".into());
        assert!(catalog.resolve_tier(ModelTier::Mini, &overrides).is_none());
    }
}
