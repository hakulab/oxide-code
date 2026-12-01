//! Data-driven model catalog storing objective model metadata.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::ProviderWire;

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
    #[error("failed to parse model catalog: {0}")]
    Toml(#[from] toml::de::Error),
}

/// Objective metadata for a single model in a [`ModelCatalog`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogModel {
    /// Unique wire model identifier (for example `gemini-4-carbon`).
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
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use tempfile::NamedTempFile;

    use super::*;

    #[test]
    fn builtin_catalog_loads_expected_models() {
        let catalog = ModelCatalog::builtin();

        let carbon = catalog.get("gemini-4-carbon").unwrap();
        assert_eq!(carbon.wire, ProviderWire::Google);
        assert!(carbon.supports_reasoning);

        let astra = catalog.get("gpt-6.2-astra").unwrap();
        assert_eq!(astra.wire, ProviderWire::OpenAi);

        let sonnet = catalog.get("claude-sonnet-5-5").unwrap();
        assert_eq!(sonnet.wire, ProviderWire::Anthropic);

        assert_eq!(catalog.models().count(), 9);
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
        "#};
        std::fs::write(file.path(), raw).unwrap();

        let catalog = ModelCatalog::load_file(file.path()).unwrap();
        assert_eq!(catalog.get("local-mini").unwrap().context_window, 64_000);

        let err = ModelCatalog::load_file("/nonexistent/ox/models.toml").unwrap_err();
        assert!(matches!(err, CatalogError::Io { .. }));
    }

    #[test]
    fn merge_overrides_existing_entries_and_adds_new_ones() {
        let mut catalog = ModelCatalog::builtin();
        let overlay = ModelCatalog::from_toml(indoc! {r#"
            [[models]]
            id = "gemini-4-carbon"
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
        "#})
        .unwrap();

        catalog.merge(overlay);

        assert_eq!(
            catalog.get("gemini-4-carbon").unwrap().context_window,
            2_097_152
        );
        assert_eq!(
            catalog.get("local-standard").unwrap().wire,
            ProviderWire::OpenAi
        );
    }
}
