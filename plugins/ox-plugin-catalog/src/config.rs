//! Configuration schema for `ox-plugin-catalog`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub(crate) const DEFAULT_MODELS_DEV_URL: &str = "https://models.dev/api.json";
pub(crate) const DEFAULT_TTL_HOURS: u64 = 24;
pub(crate) const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 15_000;

/// Supported provider wire protocols matching `ox` catalog files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum WireKind {
    Anthropic,
    Google,
    OpenAi,
}

impl WireKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::Google => "google",
            Self::OpenAi => "openai",
        }
    }

    pub(crate) const fn default_api_key_env(self) -> &'static str {
        match self {
            Self::Anthropic => "ANTHROPIC_API_KEY",
            Self::Google => "GEMINI_API_KEY",
            Self::OpenAi => "OPENAI_API_KEY",
        }
    }

    pub(crate) const fn default_base_url(self) -> &'static str {
        match self {
            Self::Anthropic => "https://api.anthropic.com/v1",
            Self::Google => "https://generativelanguage.googleapis.com/v1beta",
            Self::OpenAi => "https://api.openai.com/v1",
        }
    }
}

/// Top-level `[[plugins]].config` payload for `ox-plugin-catalog`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct CatalogPluginConfig {
    pub(crate) auto_sync: bool,
    pub(crate) ttl_hours: u64,
    pub(crate) cache_dir: Option<PathBuf>,
    pub(crate) request_timeout_ms: u64,
    pub(crate) sources: SourcesConfig,
}

impl Default for CatalogPluginConfig {
    fn default() -> Self {
        Self {
            auto_sync: true,
            ttl_hours: DEFAULT_TTL_HOURS,
            cache_dir: None,
            request_timeout_ms: DEFAULT_REQUEST_TIMEOUT_MS,
            sources: SourcesConfig::default(),
        }
    }
}

impl CatalogPluginConfig {
    pub(crate) fn resolve_cache_dir(&self) -> Option<PathBuf> {
        if let Some(dir) = self
            .cache_dir
            .as_ref()
            .filter(|p| !p.as_os_str().is_empty())
        {
            return Some(dir.clone());
        }
        ox_sys::xdg::cache_home().map(|dir| dir.join("ox").join("catalog"))
    }

    pub(crate) const fn request_timeout(&self) -> Duration {
        let ms = if self.request_timeout_ms == 0 {
            DEFAULT_REQUEST_TIMEOUT_MS
        } else {
            self.request_timeout_ms
        };
        Duration::from_millis(ms)
    }

    pub(crate) const fn ttl_seconds(&self) -> i64 {
        let secs = self.ttl_hours.saturating_mul(3600);
        if secs > i64::MAX as u64 {
            i64::MAX
        } else {
            secs.cast_signed()
        }
    }
}

/// Catalog sync sources configuration.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct SourcesConfig {
    pub(crate) models_dev: ModelsDevSourceConfig,
    pub(crate) providers: Vec<ProviderSourceConfig>,
}

/// Configuration for the `models.dev` catalog source.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ModelsDevSourceConfig {
    pub(crate) enabled: bool,
    pub(crate) url: String,
}

impl Default for ModelsDevSourceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            url: DEFAULT_MODELS_DEV_URL.to_owned(),
        }
    }
}

/// Configuration for a provider `/v1/models` discovery source.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProviderSourceConfig {
    pub(crate) name: String,
    pub(crate) wire: WireKind,
    pub(crate) base_url: Option<String>,
    pub(crate) api_key_env: Option<String>,
    pub(crate) api_key_file: Option<PathBuf>,
    #[serde(default)]
    pub(crate) extra_headers: BTreeMap<String, String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_uses_expected_values() {
        let cfg: CatalogPluginConfig = serde_json::from_str("{}").unwrap();
        assert!(cfg.auto_sync);
        assert_eq!(cfg.ttl_hours, 24);
        assert_eq!(cfg.cache_dir, None);
        assert_eq!(cfg.request_timeout_ms, 15_000);
        assert!(cfg.sources.models_dev.enabled);
        assert_eq!(cfg.sources.models_dev.url, DEFAULT_MODELS_DEV_URL);
        assert_eq!(cfg.sources.providers, Vec::new());
    }

    #[test]
    fn config_rejects_unknown_fields() {
        let err = serde_json::from_str::<CatalogPluginConfig>(r#"{"unknown": true}"#).unwrap_err();
        assert!(err.to_string().contains("unknown field"));
    }

    #[test]
    fn provider_source_parses_wire_and_optional_fields() {
        let cfg: CatalogPluginConfig = serde_json::from_str(
            r#"{
                "auto_sync": false,
                "ttl_hours": 12,
                "sources": {
                    "models_dev": { "enabled": false, "url": "https://example.invalid/api.json" },
                    "providers": [
                        {
                            "name": "local-openai",
                            "wire": "openai",
                            "base_url": "http://127.0.0.1:8000/v1",
                            "extra_headers": { "X-Custom": "1" }
                        }
                    ]
                }
            }"#,
        )
        .unwrap();
        assert!(!cfg.auto_sync);
        assert_eq!(cfg.ttl_hours, 12);
        assert!(!cfg.sources.models_dev.enabled);
        assert_eq!(cfg.sources.providers.len(), 1);
        assert_eq!(cfg.sources.providers[0].wire, WireKind::OpenAi);
    }
}
