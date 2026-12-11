//! Provider connection, authentication, and model binding configuration.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use ox_sys::process::{ProcessGroupChild, ProcessOutput};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use super::ConfigError;
use crate::client::ReasoningEffort;

const DEFAULT_AUTH_COMMAND_TIMEOUT_MS: u64 = 30_000;

/// Wire protocol spoken by a configured provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderWire {
    /// Native Google Gemini HTTP / SSE API.
    Google,
    /// OpenAI-compatible HTTP / SSE API.
    #[serde(rename = "openai")]
    OpenAi,
    /// Anthropic Messages HTTP / SSE API.
    Anthropic,
}

impl ProviderWire {
    /// Returns the lowercase wire protocol identifier matching configuration syntax.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Google => "google",
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
        }
    }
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
    /// Command whose stdout prints a bearer token or API key (args redacted in [`fmt::Debug`]).
    pub auth_command: Option<Vec<String>>,
    /// Additional HTTP headers sent with every request (values redacted in [`fmt::Debug`]).
    #[serde(default)]
    pub extra_headers: BTreeMap<String, String>,
    /// PEM CA certificate files. When non-empty, TLS verifies directly against these roots via
    /// rustls / webpki.
    #[serde(default)]
    pub extra_ca_certs: Vec<PathBuf>,
    /// Disable system and environment HTTP proxies when talking to this provider.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_proxy: bool,
    /// Optional per-request HTTP timeout in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Maximum number of retry attempts for transient HTTP or transport errors.
    pub max_retries: Option<u32>,
    /// Base backoff delay in milliseconds between retry attempts.
    pub retry_base_delay_ms: Option<u64>,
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
            let timeout_ms = self.timeout_ms.unwrap_or(DEFAULT_AUTH_COMMAND_TIMEOUT_MS);
            let mut command = Command::new(program);
            command
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            let mut child = ProcessGroupChild::spawn(&mut command).map_err(|source| {
                ConfigError::AuthCommandSpawn {
                    program: program.clone(),
                    source,
                }
            })?;

            let output = match child
                .wait_with_output(None, Some(Duration::from_millis(timeout_ms)), None)
                .await
                .map_err(|source| ConfigError::AuthCommandSpawn {
                    program: program.clone(),
                    source,
                })? {
                ProcessOutput::Completed(output) => output,
                ProcessOutput::TimedOut | ProcessOutput::Cancelled => {
                    return Err(ConfigError::AuthCommandTimeout {
                        program: program.clone(),
                        timeout_ms,
                    });
                }
            };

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
            .field("timeout_ms", &self.timeout_ms)
            .field("max_retries", &self.max_retries)
            .field("retry_base_delay_ms", &self.retry_base_delay_ms)
            .finish()
    }
}

/// Model entry binding a provider name to a wire model identifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelConfig {
    /// Key into [`super::Config::providers`].
    pub provider: String,
    /// Wire-level model identifier.
    pub model: String,
    /// Optional default output token cap.
    pub max_output_tokens: Option<u32>,
    /// Optional default reasoning effort level.
    pub reasoning_effort: Option<ReasoningEffort>,
}

#[cfg(test)]
mod tests {
    use tempfile::{NamedTempFile, tempdir};

    use super::*;
    use crate::test_support::{
        assert_process_exits, fixture_script, test_provider_config, wait_for_pid_file,
    };

    #[test]
    fn provider_wire_as_str_matches_config_names() {
        assert_eq!(ProviderWire::Google.as_str(), "google");
        assert_eq!(ProviderWire::OpenAi.as_str(), "openai");
        assert_eq!(ProviderWire::Anthropic.as_str(), "anthropic");
    }

    #[tokio::test]
    async fn resolve_api_key_precedence_and_trimming() {
        let key_file = NamedTempFile::new().unwrap();
        tokio::fs::write(key_file.path(), "  file-key \n")
            .await
            .unwrap();
        let blank_file = NamedTempFile::new().unwrap();
        tokio::fs::write(blank_file.path(), "  \n ").await.unwrap();

        let auth_cmd = vec!["sh".into(), "-c".into(), r"printf ' cmd-token \n'".into()];
        let blank_cmd = vec!["sh".into(), "-c".into(), r"printf '   \n'".into()];

        // api_key takes precedence over api_key_file and auth_command.
        let all_set = ProviderConfig {
            api_key: Some("  inline-key \n".into()),
            api_key_file: Some(key_file.path().to_path_buf()),
            auth_command: Some(auth_cmd.clone()),
            ..test_provider_config(ProviderWire::Google)
        };
        assert_eq!(
            all_set.resolve_api_key().await.unwrap().as_deref(),
            Some("inline-key")
        );

        // Blank api_key falls through to api_key_file.
        let blank_inline = ProviderConfig {
            api_key: Some("   \t\n ".into()),
            ..all_set
        };
        assert_eq!(
            blank_inline.resolve_api_key().await.unwrap().as_deref(),
            Some("file-key")
        );

        // Blank api_key_file falls through to auth_command.
        let blank_file_cfg = ProviderConfig {
            api_key_file: Some(blank_file.path().to_path_buf()),
            ..blank_inline
        };
        assert_eq!(
            blank_file_cfg.resolve_api_key().await.unwrap().as_deref(),
            Some("cmd-token")
        );

        // Blank auth_command resolves to None.
        let all_blank = ProviderConfig {
            auth_command: Some(blank_cmd),
            ..blank_file_cfg
        };
        assert_eq!(all_blank.resolve_api_key().await.unwrap(), None);
    }

    #[tokio::test]
    async fn resolve_api_key_reports_missing_file() {
        let cfg = ProviderConfig {
            api_key_file: Some(PathBuf::from("/nonexistent/path/to/api.key")),
            ..test_provider_config(ProviderWire::Google)
        };
        let err = cfg.resolve_api_key().await.unwrap_err();
        assert!(matches!(err, ConfigError::KeyFile { .. }));
    }

    #[tokio::test]
    async fn resolve_api_key_reports_auth_command_errors() {
        type ErrorPredicate = fn(&ConfigError) -> bool;

        let base = test_provider_config(ProviderWire::Google);
        let cases: [(&str, Vec<String>, Option<u64>, ErrorPredicate); 5] = [
            ("empty command", Vec::new(), None, |err| {
                matches!(err, ConfigError::EmptyAuthCommand)
            }),
            (
                "missing binary",
                vec!["/nonexistent/ox-auth-binary".into()],
                None,
                |err| matches!(err, ConfigError::AuthCommandSpawn { .. }),
            ),
            (
                "non-zero exit",
                vec!["sh".into(), "-c".into(), "exit 2".into()],
                None,
                |err| matches!(err, ConfigError::AuthCommandFailed { .. }),
            ),
            (
                "invalid utf-8",
                vec!["sh".into(), "-c".into(), "printf '\\377\\376'".into()],
                None,
                |err| matches!(err, ConfigError::AuthCommandUtf8 { .. }),
            ),
            (
                "timeout",
                vec!["sh".into(), "-c".into(), "sleep 5".into()],
                Some(100),
                |err| {
                    matches!(
                        err,
                        ConfigError::AuthCommandTimeout {
                            timeout_ms: 100,
                            ..
                        }
                    )
                },
            ),
        ];

        for (label, command, timeout_ms, predicate) in cases {
            let cfg = ProviderConfig {
                auth_command: Some(command),
                timeout_ms,
                ..base.clone()
            };
            let err = cfg.resolve_api_key().await.expect_err(label);
            assert!(predicate(&err), "case `{label}` got unexpected {err:?}");
        }
    }

    #[tokio::test]
    async fn resolve_api_key_auth_command_timeout_kills_grandchild() {
        let dir = tempdir().expect("tempdir");
        let pid_file = dir.path().join("auth-grandchild.pid");
        let script = fixture_script("spawn_grandchild.sh");

        let cfg = ProviderConfig {
            auth_command: Some(vec![
                "sh".into(),
                script.to_string_lossy().into_owned(),
                pid_file.to_string_lossy().into_owned(),
            ]),
            timeout_ms: Some(2_000),
            ..test_provider_config(ProviderWire::Google)
        };
        assert!(matches!(
            cfg.resolve_api_key().await.unwrap_err(),
            ConfigError::AuthCommandTimeout {
                timeout_ms: 2_000,
                ..
            }
        ));

        let grandchild = wait_for_pid_file(&pid_file).await;
        assert_process_exits(grandchild, "timed-out auth_command should kill grandchild").await;
    }

    #[test]
    fn debug_redacts_secrets() {
        let mut extra_headers = BTreeMap::new();
        extra_headers.insert("Authorization".into(), "Bearer super-secret-token".into());

        let cfg = ProviderConfig {
            base_url: Some("https://example.invalid/v1beta".into()),
            api_key: Some("secret-api-key-value".into()),
            auth_command: Some(vec![
                "my-auth-helper".into(),
                "--token".into(),
                "super-secret-arg".into(),
            ]),
            extra_headers,
            no_proxy: true,
            ..test_provider_config(ProviderWire::Google)
        };

        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("secret-api-key-value"));
        assert!(!rendered.contains("super-secret-token"));
        assert!(!rendered.contains("super-secret-arg"));
        assert!(rendered.contains("my-auth-helper"));
        assert!(rendered.contains("[REDACTED]"));
    }

    #[test]
    fn debug_formats_auth_command_variants() {
        let base = test_provider_config(ProviderWire::Google);

        let prog_only = ProviderConfig {
            auth_command: Some(vec!["auth-helper".into()]),
            ..base.clone()
        };
        let rendered = format!("{prog_only:?}");
        assert!(rendered.contains("auth-helper"));
        assert!(!rendered.contains("[REDACTED]"));

        let empty_cmd = ProviderConfig {
            auth_command: Some(Vec::new()),
            ..base
        };
        assert!(format!("{empty_cmd:?}").contains("auth_command: Some([])"));
    }
}
