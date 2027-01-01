//! Plugin configuration, endpoint URL validation, and hardened HTTP client construction.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::time::Duration;

use ox_sys::xdg;
use reqwest::Url;
use reqwest::redirect::{Action, Attempt, Policy};
use serde::Deserialize;
use thiserror::Error;

/// Default OpenAI OAuth issuer URL.
pub(crate) const DEFAULT_ISSUER: &str = "https://auth.openai.com";

/// Default OpenAI OAuth public client identifier.
// cspell:disable-next-line
pub(crate) const DEFAULT_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

/// Default `ChatGPT` Codex backend API base URL.
pub(crate) const DEFAULT_BACKEND_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

/// Default loopback host for the OAuth authorization callback listener.
pub(crate) const DEFAULT_CALLBACK_HOST: &str = "127.0.0.1";

/// Default loopback port for the OAuth authorization callback listener.
pub(crate) const DEFAULT_CALLBACK_PORT: u16 = 1455;

/// Default HTTP path for the OAuth authorization callback listener.
pub(crate) const DEFAULT_CALLBACK_PATH: &str = "/auth/callback";

/// Environment variable overriding the default token store file path.
pub(crate) const STORE_PATH_ENV: &str = "OX_OPENAI_AUTH_STORE";

/// Relative path under `$XDG_STATE_HOME/ox/` for the token store file.
pub(crate) const DEFAULT_STORE_RELATIVE: &str = "openai-auth.json";

/// Honest `originator` identifier sent on OAuth authorize URLs and Codex backend requests.
pub(crate) const ORIGINATOR: &str = "oxide-code";

const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_SAME_ORIGIN_REDIRECTS: usize = 5;

/// Configuration validation errors.
#[derive(Debug, Error)]
pub(crate) enum ConfigError {
    /// An endpoint URL failed parsing or violated the HTTPS / loopback policy.
    #[error("invalid {label} URL: {reason}")]
    InvalidUrl {
        /// Human-readable field label.
        label: &'static str,
        /// Validation failure detail.
        reason: String,
    },
    /// A required configuration field was empty or malformed.
    #[error("invalid plugin configuration: {0}")]
    InvalidField(String),
    /// Could not determine a state directory for persisting tokens.
    #[error("unable to determine XDG state directory for OpenAI auth token store")]
    NoStateDir,
    /// Failed to construct the HTTP client.
    #[error("failed to construct HTTP client: {0}")]
    HttpClient(String),
}

/// Configuration parsed from `InitializeParams.config`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct PluginConfig {
    /// OAuth issuer base URL (default: `https://auth.openai.com`).
    pub(crate) issuer: String,
    /// OAuth public client identifier.
    pub(crate) client_id: String,
    /// Backend API base URL returned in `auth/resolve`.
    pub(crate) backend_base_url: String,
    /// Loopback host for the local OAuth callback listener.
    pub(crate) callback_host: String,
    /// Loopback port for the local OAuth callback listener (`0` selects an ephemeral port).
    pub(crate) callback_port: u16,
    /// Callback request path (must begin with `/`).
    pub(crate) callback_path: String,
    /// Optional explicit `ChatGPT` account ID override.
    pub(crate) account_id: Option<String>,
    /// Optional explicit token store file path override.
    pub(crate) store_path: Option<PathBuf>,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            issuer: DEFAULT_ISSUER.to_owned(),
            client_id: DEFAULT_CLIENT_ID.to_owned(),
            backend_base_url: DEFAULT_BACKEND_BASE_URL.to_owned(),
            callback_host: DEFAULT_CALLBACK_HOST.to_owned(),
            callback_port: DEFAULT_CALLBACK_PORT,
            callback_path: DEFAULT_CALLBACK_PATH.to_owned(),
            account_id: None,
            store_path: None,
        }
    }
}

impl PluginConfig {
    /// Validates URLs, callback settings, and client identifier.
    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        _ = validate_endpoint_url(&self.issuer, "issuer")?;
        _ = validate_endpoint_url(&self.backend_base_url, "backend_base_url")?;

        if self.client_id.trim().is_empty() {
            return Err(ConfigError::InvalidField(
                "`client_id` must not be empty".to_owned(),
            ));
        }
        if let Some(account_id) = &self.account_id
            && account_id.trim().is_empty()
        {
            return Err(ConfigError::InvalidField(
                "`account_id` must not be empty".to_owned(),
            ));
        }
        if !self.callback_path.starts_with('/') {
            return Err(ConfigError::InvalidField(
                "`callback_path` must start with `/`".to_owned(),
            ));
        }
        if !is_loopback_host(&self.callback_host) {
            let callback_host = &self.callback_host;
            return Err(ConfigError::InvalidField(format!(
                "`callback_host` must be a loopback address (`127.0.0.1`, `::1`, or `localhost`), got `{callback_host}`"
            )));
        }

        Ok(())
    }

    /// Returns [`Self::issuer`] without a trailing slash for endpoint path joins.
    pub(crate) fn issuer_base(&self) -> &str {
        self.issuer.trim().trim_end_matches('/')
    }

    /// Resolves the token store path from `store_path`, `OX_OPENAI_AUTH_STORE`, or
    /// `$XDG_STATE_HOME/ox/openai-auth.json`.
    pub(crate) fn resolve_store_path(&self) -> Result<PathBuf, ConfigError> {
        xdg::resolve_state_path(
            self.store_path.as_deref(),
            Some(STORE_PATH_ENV),
            DEFAULT_STORE_RELATIVE,
        )
        .ok_or(ConfigError::NoStateDir)
    }
}

/// Validates that `raw` is a syntactically valid `https://` URL, or an `http://` URL targeting a
/// loopback host (`localhost`, `127.0.0.1`, `[::1]`).
pub(crate) fn validate_endpoint_url(raw: &str, label: &'static str) -> Result<Url, ConfigError> {
    let url = Url::parse(raw.trim()).map_err(|err| ConfigError::InvalidUrl {
        label,
        reason: err.to_string(),
    })?;

    match url.scheme() {
        "https" => Ok(url),
        "http" if is_loopback_url(&url) => Ok(url),
        "http" => Err(ConfigError::InvalidUrl {
            label,
            reason: "plain HTTP is only permitted for loopback hosts (localhost, 127.0.0.1, [::1])"
                .to_owned(),
        }),
        other => Err(ConfigError::InvalidUrl {
            label,
            reason: format!("unsupported URL scheme `{other}`"),
        }),
    }
}

/// Returns the honest plugin `User-Agent` header value (`oxide-code/<version>`).
pub(crate) fn plugin_user_agent() -> String {
    format!("{ORIGINATOR}/{}", env!("CARGO_PKG_VERSION"))
}

/// Builds a `reqwest::Client` that blocks cross-origin redirects and enforces request timeouts.
pub(crate) fn build_http_client() -> Result<reqwest::Client, ConfigError> {
    reqwest::Client::builder()
        .timeout(HTTP_REQUEST_TIMEOUT)
        .user_agent(plugin_user_agent())
        .redirect(Policy::custom(same_origin_redirect_policy))
        .build()
        .map_err(|err| ConfigError::HttpClient(err.to_string()))
}

// Only 307 / 308 preserve POST method and body for OAuth token endpoints, and cross-origin
// redirects are blocked so credentials are never forwarded elsewhere.
fn same_origin_redirect_policy(attempt: Attempt) -> Action {
    if attempt.previous().len() >= MAX_SAME_ORIGIN_REDIRECTS {
        return attempt.error("too many redirects");
    }
    if let Some(prev) = attempt.previous().last()
        && !same_origin(prev, attempt.url())
    {
        return attempt.error("cross-origin redirects are disabled for OAuth requests");
    }
    if !matches!(attempt.status().as_u16(), 307 | 308) {
        return attempt.error("only 307 and 308 redirects are permitted for OAuth requests");
    }
    attempt.follow()
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

fn is_loopback_url(url: &Url) -> bool {
    url.host_str().is_some_and(is_loopback_host)
}

fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let bare = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    match bare.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4 == Ipv4Addr::LOCALHOST,
        Ok(IpAddr::V6(v6)) => v6 == Ipv6Addr::LOCALHOST,
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{PluginConfig, build_http_client, validate_endpoint_url};

    #[test]
    fn config_validates_defaults_and_rejects_invalid_callback_settings() {
        PluginConfig::default()
            .validate()
            .expect("default config should validate");

        let bad_host = PluginConfig {
            callback_host: "0.0.0.0".to_owned(),
            ..PluginConfig::default()
        };
        assert!(bad_host.validate().is_err());

        let bad_path = PluginConfig {
            callback_path: "auth/callback".to_owned(),
            ..PluginConfig::default()
        };
        assert!(bad_path.validate().is_err());

        for blank in ["", "   \t\n"] {
            let bad_account = PluginConfig {
                account_id: Some(blank.to_owned()),
                ..PluginConfig::default()
            };
            assert!(bad_account.validate().is_err());
        }
    }

    #[test]
    fn validate_endpoint_url_enforces_https_for_non_loopback() {
        assert!(validate_endpoint_url("https://auth.openai.com", "issuer").is_ok());
        assert!(validate_endpoint_url("http://127.0.0.1:8080", "issuer").is_ok());
        assert!(validate_endpoint_url("http://localhost:8080", "issuer").is_ok());
        assert!(validate_endpoint_url("http://[::1]:8080", "issuer").is_ok());

        let err = validate_endpoint_url("http://auth.openai.com", "issuer")
            .expect_err("plain HTTP for non-loopback must fail");
        assert!(err.to_string().contains("loopback"));

        let err = validate_endpoint_url("ftp://auth.openai.com", "issuer")
            .expect_err("non-HTTP scheme must fail");
        assert!(err.to_string().contains("unsupported URL scheme"));
    }

    #[tokio::test]
    async fn http_client_allows_same_origin_307_and_308_and_rejects_302_cross_origin_and_loops() {
        let server = MockServer::start().await;
        let other_server = MockServer::start().await;
        let base = server.uri();
        let other_base = other_server.uri();
        let client = build_http_client().expect("build http client");

        Mock::given(method("POST"))
            .and(path("/dest"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&server)
            .await;

        for (route, status) in [("/redirect-307", 307), ("/redirect-308", 308)] {
            Mock::given(method("POST"))
                .and(path(route))
                .respond_with(
                    ResponseTemplate::new(status).insert_header("Location", format!("{base}/dest")),
                )
                .mount(&server)
                .await;
            let resp = client
                .post(format!("{base}{route}"))
                .send()
                .await
                .expect("same-origin 307/308 should succeed");
            assert_eq!(resp.status(), reqwest::StatusCode::OK);
        }

        // 302 redirect is rejected to prevent POST-to-GET downgrade.
        Mock::given(method("POST"))
            .and(path("/redirect-302"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("Location", format!("{base}/dest")),
            )
            .mount(&server)
            .await;
        assert!(
            client
                .post(format!("{base}/redirect-302"))
                .send()
                .await
                .is_err()
        );

        // Cross-origin 307 redirect is rejected.
        Mock::given(method("POST"))
            .and(path("/redirect-cross"))
            .respond_with(
                ResponseTemplate::new(307).insert_header("Location", format!("{other_base}/dest")),
            )
            .mount(&server)
            .await;
        assert!(
            client
                .post(format!("{base}/redirect-cross"))
                .send()
                .await
                .is_err()
        );

        // >5 same-origin redirects are rejected.
        Mock::given(method("POST"))
            .and(path("/redirect-loop"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("Location", format!("{base}/redirect-loop")),
            )
            .mount(&server)
            .await;
        assert!(
            client
                .post(format!("{base}/redirect-loop"))
                .send()
                .await
                .is_err()
        );
    }
}
