//! Provider, model, and workspace configuration with redacted secret handling.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::process::Command;

use crate::client::ReasoningEffort;

/// Errors produced while loading or resolving configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// Failed to parse TOML configuration.
    #[error("failed to parse configuration: {0}")]
    Toml(#[from] toml::de::Error),
    /// Failed to read an API key file.
    #[error("failed to read API key file {path}: {source}")]
    KeyFile {
        /// Path to the unreadable key file.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// `auth_command` was empty.
    #[error("auth_command must contain at least an executable name")]
    EmptyAuthCommand,
    /// Failed to spawn or execute `auth_command`.
    #[error("failed to execute auth_command `{program}`: {source}")]
    AuthCommandSpawn {
        /// Executable name.
        program: String,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// `auth_command` exited with a non-zero status.
    #[error("auth_command `{program}` exited with status {status}")]
    AuthCommandFailed {
        /// Executable name.
        program: String,
        /// Exit status string.
        status: String,
    },
    /// `auth_command` produced non-UTF-8 output.
    #[error("auth_command `{program}` produced non-UTF-8 output: {source}")]
    AuthCommandUtf8 {
        /// Executable name.
        program: String,
        /// UTF-8 decoding error.
        source: std::string::FromUtf8Error,
    },
}

/// Wire protocol spoken by a configured provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderWire {
    /// Native Google Gemini HTTP/SSE API.
    Google,
    /// OpenAI-compatible HTTP/SSE API.
    #[serde(rename = "openai", alias = "open-ai")]
    OpenAi,
    /// Anthropic Messages HTTP/SSE API.
    Anthropic,
}

/// Connection, authentication, and TLS settings for a single provider.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfig {
    /// Wire protocol to use when talking to this provider.
    pub wire: ProviderWire,
    /// Optional base URL overriding the wire's default endpoint.
    pub base_url: Option<String>,
    /// Inline API key (redacted in [`fmt::Debug`]).
    pub api_key: Option<String>,
    /// Path to a file containing the API key.
    pub api_key_file: Option<PathBuf>,
    /// Command whose stdout yields a bearer token or API key (arguments redacted in [`fmt::Debug`]).
    pub auth_command: Option<Vec<String>>,
    /// Additional HTTP headers sent with every request (values redacted in [`fmt::Debug`]).
    #[serde(default)]
    pub extra_headers: BTreeMap<String, String>,
    /// PEM CA certificate files. When non-empty, TLS verifies directly against these roots via
    /// rustls / webpki.
    #[serde(default)]
    pub extra_ca_certs: Vec<PathBuf>,
    /// Disable system and environment HTTP proxies when talking to this provider.
    #[serde(default)]
    pub no_proxy: bool,
}

impl ProviderConfig {
    /// Resolves the provider's API key or token from `api_key`, `api_key_file`, or `auth_command`,
    /// trimming surrounding whitespace.
    pub async fn resolve_api_key(&self) -> Result<Option<String>, ConfigError> {
        if let Some(key) = &self.api_key {
            let trimmed = key.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_owned()));
            }
        }

        if let Some(path) = &self.api_key_file {
            let raw =
                tokio::fs::read_to_string(path)
                    .await
                    .map_err(|source| ConfigError::KeyFile {
                        path: path.clone(),
                        source,
                    })?;
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_owned()));
            }
        }

        if let Some(cmd) = &self.auth_command {
            let (program, args) = cmd.split_first().ok_or(ConfigError::EmptyAuthCommand)?;
            let output = Command::new(program)
                .args(args)
                .output()
                .await
                .map_err(|source| ConfigError::AuthCommandSpawn {
                    program: program.clone(),
                    source,
                })?;

            if !output.status.success() {
                return Err(ConfigError::AuthCommandFailed {
                    program: program.clone(),
                    status: output.status.to_string(),
                });
            }

            let stdout = String::from_utf8(output.stdout).map_err(|source| {
                ConfigError::AuthCommandUtf8 {
                    program: program.clone(),
                    source,
                }
            })?;
            let trimmed = stdout.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_owned()));
            }
        }

        Ok(None)
    }
}

impl fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: BTreeMap<&str, &str> = self
            .extra_headers
            .keys()
            .map(|k| (k.as_str(), "[REDACTED]"))
            .collect();
        let redacted_auth_command = self.auth_command.as_ref().map(|cmd| {
            if let Some((program, args)) = cmd.split_first() {
                if args.is_empty() {
                    vec![program.as_str()]
                } else {
                    vec![program.as_str(), "[REDACTED]"]
                }
            } else {
                Vec::new()
            }
        });

        f.debug_struct("ProviderConfig")
            .field("wire", &self.wire)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("api_key_file", &self.api_key_file)
            .field("auth_command", &redacted_auth_command)
            .field("extra_headers", &redacted_headers)
            .field("extra_ca_certs", &self.extra_ca_certs)
            .field("no_proxy", &self.no_proxy)
            .finish()
    }
}

/// Model entry binding a provider name to a wire model identifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelConfig {
    /// Key into [`Config::providers`].
    pub provider: String,
    /// Wire-level model identifier.
    pub model: String,
    /// Optional default output token cap.
    pub max_output_tokens: Option<u32>,
    /// Optional default reasoning effort level.
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Top-level `oxide-code` configuration.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    /// Named provider definitions.
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    /// Named model definitions.
    #[serde(default)]
    pub models: BTreeMap<String, ModelConfig>,
    /// Optional default model key into [`Config::models`].
    pub default_model: Option<String>,
}

impl Config {
    /// Parses a [`Config`] from a TOML string.
    pub fn from_toml(input: &str) -> Result<Self, ConfigError> {
        Ok(toml::from_str(input)?)
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use tempfile::NamedTempFile;

    use super::*;

    #[test]
    fn debug_redacts_secrets() {
        let mut extra_headers = BTreeMap::new();
        extra_headers.insert("Authorization".into(), "Bearer super-secret-token".into());

        let cfg = ProviderConfig {
            wire: ProviderWire::Google,
            base_url: Some("https://example.invalid/v1beta".into()),
            api_key: Some("secret-api-key-value".into()),
            api_key_file: None,
            auth_command: Some(vec![
                "my-auth-helper".into(),
                "--token".into(),
                "super-secret-arg".into(),
            ]),
            extra_headers,
            extra_ca_certs: Vec::new(),
            no_proxy: true,
        };

        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("secret-api-key-value"));
        assert!(!rendered.contains("super-secret-token"));
        assert!(!rendered.contains("super-secret-arg"));
        assert!(rendered.contains("my-auth-helper"));
        assert!(rendered.contains("[REDACTED]"));
    }

    #[test]
    fn config_parses_from_toml() {
        let raw = indoc! {r#"
            default_model = "fast"

            [providers.google]
            wire = "google"
            base_url = "https://generativelanguage.googleapis.com/v1beta"
            no_proxy = true

            [models.fast]
            provider = "google"
            model = "gemini-4-hydrogen"
            max_output_tokens = 4096
            reasoning_effort = "high"
        "#};

        let cfg = Config::from_toml(raw).unwrap();
        assert_eq!(cfg.default_model.as_deref(), Some("fast"));
        assert_eq!(cfg.providers["google"].wire, ProviderWire::Google);
        assert_eq!(cfg.models["fast"].model, "gemini-4-hydrogen");
        assert_eq!(cfg.models["fast"].max_output_tokens, Some(4096));
        assert_eq!(
            cfg.models["fast"].reasoning_effort,
            Some(ReasoningEffort::High)
        );
    }

    #[tokio::test]
    async fn resolve_api_key_trims_file_contents() {
        let file = NamedTempFile::new().unwrap();
        tokio::fs::write(file.path(), "  my-test-key \n")
            .await
            .unwrap();

        let cfg = ProviderConfig {
            wire: ProviderWire::Google,
            base_url: None,
            api_key: None,
            api_key_file: Some(file.path().to_path_buf()),
            auth_command: None,
            extra_headers: BTreeMap::new(),
            extra_ca_certs: Vec::new(),
            no_proxy: false,
        };

        let key = cfg.resolve_api_key().await.unwrap();
        assert_eq!(key.as_deref(), Some("my-test-key"));
    }
}
