//! Unified provider configuration for multi-wire model clients.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::util::path::expand_user;

/// Wire protocol a provider endpoint speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderWire {
    Google,
    #[serde(rename = "openai")]
    OpenAi,
    Anthropic,
}

impl ProviderWire {
    /// Default API base URL when `base_url` is omitted.
    pub const fn default_base_url(self) -> &'static str {
        match self {
            Self::Google => "https://generativelanguage.googleapis.com/v1beta",
            Self::OpenAi => "https://api.openai.com/v1",
            Self::Anthropic => "https://api.anthropic.com",
        }
    }
}

/// Configuration for one model provider endpoint.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    pub wire: ProviderWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_command: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_ca_certs: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_proxy: bool,
}

impl ProviderConfig {
    /// Effective base URL, falling back to the wire's default.
    pub fn effective_base_url(&self) -> &str {
        self.base_url
            .as_deref()
            .unwrap_or_else(|| self.wire.default_base_url())
    }

    /// Resolves the API key from `api_key` or `api_key_file` (trimmed). Never logs the secret.
    pub fn resolve_api_key(&self) -> Result<Option<String>> {
        if let Some(key) = &self.api_key {
            let trimmed = key.trim();
            ensure!(!trimmed.is_empty(), "provider api_key must not be empty");
            return Ok(Some(trimmed.to_owned()));
        }
        let Some(raw_path) = &self.api_key_file else {
            return Ok(None);
        };
        let path = expand_user(&raw_path.to_string_lossy())
            .with_context(|| format!("invalid provider api_key_file {}", raw_path.display()))?;
        let contents = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read provider api_key_file {}", path.display()))?;
        let trimmed = contents.trim();
        ensure!(
            !trimmed.is_empty(),
            "provider api_key_file {} is empty",
            path.display(),
        );
        Ok(Some(trimmed.to_owned()))
    }
}

impl fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderConfig")
            .field("wire", &self.wire)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("api_key_file", &self.api_key_file)
            .field("auth_command", &self.auth_command)
            .field(
                "extra_headers",
                &self.extra_headers.keys().collect::<Vec<_>>(),
            )
            .field("extra_ca_certs", &self.extra_ca_certs)
            .field("no_proxy", &self.no_proxy)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn deserializes_minimal_toml_with_defaults() {
        let cfg: ProviderConfig = toml::from_str(r#"wire = "google""#).unwrap();
        assert_eq!(cfg.wire, ProviderWire::Google);
        assert_eq!(
            cfg.effective_base_url(),
            "https://generativelanguage.googleapis.com/v1beta"
        );
        assert!(cfg.api_key.is_none());
        assert!(cfg.api_key_file.is_none());
        assert!(cfg.auth_command.is_none());
        assert!(cfg.extra_headers.is_empty());
        assert!(cfg.extra_ca_certs.is_none());
        assert!(!cfg.no_proxy);
    }

    #[test]
    fn deserializes_full_toml_and_all_wires() {
        let raw = indoc! {r#"
            wire = "openai"
            base_url = "https://gateway.example.com/v1"
            api_key = "sk-test-secret"
            auth_command = "gcloud auth print-access-token"
            extra_ca_certs = "/etc/ssl/corp.pem"
            no_proxy = true

            [extra_headers]
            x-team = "core"
            x-trace = "1"
        "#};
        let cfg: ProviderConfig = toml::from_str(raw).unwrap();
        assert_eq!(cfg.wire, ProviderWire::OpenAi);
        assert_eq!(cfg.effective_base_url(), "https://gateway.example.com/v1");
        assert_eq!(cfg.api_key.as_deref(), Some("sk-test-secret"));
        assert_eq!(
            cfg.auth_command.as_deref(),
            Some("gcloud auth print-access-token")
        );
        assert_eq!(
            cfg.extra_headers.get("x-team").map(String::as_str),
            Some("core")
        );
        assert_eq!(cfg.extra_ca_certs, Some(PathBuf::from("/etc/ssl/corp.pem")));
        assert!(cfg.no_proxy);

        let anthropic: ProviderConfig = toml::from_str(r#"wire = "anthropic""#).unwrap();
        assert_eq!(anthropic.wire, ProviderWire::Anthropic);
    }

    #[test]
    fn resolves_api_key_from_file_and_redacts_debug() {
        let dir = TempDir::new().unwrap();
        let secret_path = dir.path().join("key.txt");
        std::fs::write(&secret_path, "  super-secret-token\n").unwrap();

        let cfg = ProviderConfig {
            wire: ProviderWire::Google,
            base_url: None,
            api_key: None,
            api_key_file: Some(secret_path),
            auth_command: None,
            extra_headers: BTreeMap::from([("x-auth".to_owned(), "header-secret".to_owned())]),
            extra_ca_certs: None,
            no_proxy: false,
        };
        assert_eq!(
            cfg.resolve_api_key().unwrap().as_deref(),
            Some("super-secret-token")
        );

        let inline = ProviderConfig {
            api_key: Some("inline-secret-value".to_owned()),
            ..cfg
        };
        let debug = format!("{inline:?}");
        assert!(!debug.contains("inline-secret-value"));
        assert!(!debug.contains("header-secret"));
        assert!(debug.contains("<redacted>"));
        assert!(debug.contains("x-auth"));

        let blank = ProviderConfig {
            api_key: Some("   \n\t ".to_owned()),
            ..inline
        };
        assert!(blank.resolve_api_key().is_err());
    }
}
