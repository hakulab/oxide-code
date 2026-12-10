//! Data-driven model catalog storing objective model metadata.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::client::ReasoningEffort;
use crate::config::ProviderWire;
use crate::fs::read_optional;
use crate::xdg;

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
}

fn format_toml_error(path: Option<&Path>, source: &toml::de::Error) -> String {
    match path {
        Some(path) => format!("failed to parse model catalog {}: {source}", path.display()),
        None => format!("failed to parse model catalog: {source}"),
    }
}

/// Input media modality accepted by a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputModality {
    /// Plain text input.
    Text,
    /// Raster or vector image input.
    Image,
    /// PDF document input.
    Pdf,
    /// Audio input.
    Audio,
    /// Video input.
    Video,
}

fn default_input_modalities() -> Vec<InputModality> {
    vec![InputModality::Text]
}

/// Objective metadata for a single model in a [`ModelCatalog`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogModel {
    /// Unique wire model identifier (for example `gemini-4-carbon`).
    pub id: String,
    /// Optional human-friendly display name shown in the TUI (for example `Gemini 4 Carbon`).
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
        let modality = if ty.eq_ignore_ascii_case("text") {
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
        Self::from_toml_with_path(input, None)
    }

    fn from_toml_with_path(input: &str, path: Option<&Path>) -> Result<Self, CatalogError> {
        let raw: RawCatalog = toml::from_str(input).map_err(|source| CatalogError::Toml {
            path: path.map(Path::to_path_buf),
            source,
        })?;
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
        Self::from_toml_with_path(&raw, Some(path))
    }

    /// Loads the built-in catalog merged with optional user (`$XDG_CONFIG_HOME/ox/models.toml`) and
    /// project (`<project_root>/.ox/models.toml`) override files.
    pub fn load(project_root: Option<&Path>) -> Result<Self, CatalogError> {
        Self::load_with_config_home(xdg::config_home().as_deref(), project_root)
    }

    fn load_with_config_home(
        config_home: Option<&Path>,
        project_root: Option<&Path>,
    ) -> Result<Self, CatalogError> {
        let user_path = config_home.map(|dir| dir.join("ox").join("models.toml"));
        let project_path = project_root.map(|root| root.join(".ox").join("models.toml"));
        Self::load_from(user_path.as_deref(), project_path.as_deref())
    }

    /// Loads the built-in catalog merged with explicit optional user and project override files.
    ///
    /// Missing files are ignored. Project entries take precedence over user entries, which take
    /// precedence over built-in entries.
    pub fn load_from(
        user_path: Option<&Path>,
        project_path: Option<&Path>,
    ) -> Result<Self, CatalogError> {
        let mut catalog = Self::builtin();
        for path in [user_path, project_path].into_iter().flatten() {
            if let Some(raw) = read_optional(path).map_err(|source| CatalogError::Io {
                path: path.to_path_buf(),
                source,
            })? {
                catalog.merge(Self::from_toml_with_path(&raw, Some(path))?);
            }
        }
        Ok(catalog)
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
    use indoc::{formatdoc, indoc};
    use tempfile::{NamedTempFile, TempDir};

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
    fn load_discovers_project_models_toml() {
        let dir = TempDir::new().unwrap();
        let project_ox = dir.path().join(".ox");
        std::fs::create_dir_all(&project_ox).unwrap();
        std::fs::write(
            project_ox.join("models.toml"),
            indoc! {r#"
                [[models]]
                id = "project-local-model"
                provider_wire = "openai"
                context_window = 16384
                max_output_tokens = 2048
                supports_reasoning = false
            "#},
        )
        .unwrap();

        let builtin_id = ModelCatalog::builtin().models().next().unwrap().id.clone();
        let catalog = ModelCatalog::load_with_config_home(None, Some(dir.path())).unwrap();
        assert!(catalog.get("project-local-model").is_some());
        assert!(catalog.get(&builtin_id).is_some());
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
    fn clamp_reasoning_effort_handles_non_reasoning_and_supported_efforts() {
        let non_reasoning = CatalogModel {
            id: "my-local-model".to_owned(),
            name: None,
            wire: ProviderWire::OpenAi,
            context_window: 32_768,
            max_output_tokens: 4_096,
            supports_reasoning: false,
            supported_efforts: vec![ReasoningEffort::Low],
            input_modalities: vec![InputModality::Text],
            max_attachment_bytes: None,
        };
        assert_eq!(non_reasoning.display_name(), "my-local-model");
        assert_eq!(
            non_reasoning.clamp_reasoning_effort(ReasoningEffort::High),
            None
        );

        let unconstrained = CatalogModel {
            id: "my-reasoning-model".to_owned(),
            name: Some("My Reasoning Model".to_owned()),
            wire: ProviderWire::OpenAi,
            context_window: 128_000,
            max_output_tokens: 16_384,
            supports_reasoning: true,
            supported_efforts: Vec::new(),
            input_modalities: vec![InputModality::Text],
            max_attachment_bytes: None,
        };
        assert_eq!(unconstrained.display_name(), "My Reasoning Model");
        assert_eq!(
            unconstrained.clamp_reasoning_effort(ReasoningEffort::Xhigh),
            Some(ReasoningEffort::Xhigh)
        );

        let bounded_unsorted = CatalogModel {
            id: "my-bounded-model".to_owned(),
            name: None,
            wire: ProviderWire::OpenAi,
            context_window: 128_000,
            max_output_tokens: 16_384,
            supports_reasoning: true,
            supported_efforts: vec![ReasoningEffort::High, ReasoningEffort::Low],
            input_modalities: vec![InputModality::Text],
            max_attachment_bytes: None,
        };
        assert_eq!(
            bounded_unsorted.clamp_reasoning_effort(ReasoningEffort::High),
            Some(ReasoningEffort::High)
        );
        assert_eq!(
            bounded_unsorted.clamp_reasoning_effort(ReasoningEffort::Xhigh),
            Some(ReasoningEffort::High)
        );
        assert_eq!(
            bounded_unsorted.clamp_reasoning_effort(ReasoningEffort::Max),
            Some(ReasoningEffort::High)
        );
        assert_eq!(
            bounded_unsorted.clamp_reasoning_effort(ReasoningEffort::Medium),
            Some(ReasoningEffort::Low)
        );
        assert_eq!(
            bounded_unsorted.clamp_reasoning_effort(ReasoningEffort::Minimal),
            Some(ReasoningEffort::Low)
        );
        assert_eq!(
            bounded_unsorted.clamp_reasoning_effort(ReasoningEffort::Off),
            Some(ReasoningEffort::Low)
        );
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
}
