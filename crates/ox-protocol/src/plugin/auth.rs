//! Provider authentication wire DTOs for the plugin protocol.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

/// JSON-RPC application error code indicating interactive provider authentication is required.
pub const AUTH_REQUIRED_ERROR_CODE: i64 = -32010;

/// Host request method sent to resolve provider credentials and transport overrides.
pub const METHOD_AUTH_RESOLVE: &str = "auth/resolve";

/// Host request method sent to start interactive provider authentication.
pub const METHOD_AUTH_LOGIN: &str = "auth/login";

/// Host request method sent to inspect stored provider authentication status.
pub const METHOD_AUTH_STATUS: &str = "auth/status";

/// Host request method sent to clear stored provider credentials.
pub const METHOD_AUTH_LOGOUT: &str = "auth/logout";

/// Plugin notification method emitted for interactive provider authentication challenges.
pub const METHOD_AUTH_CHALLENGE: &str = "auth/challenge";

/// Parameters for the `auth/resolve` host request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct AuthResolveParams {
    /// Configured provider name being authenticated.
    pub provider: String,
    /// Wire protocol identifier targeted by the provider.
    pub wire: String,
    /// Whether to bypass cached credentials and force a token refresh.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force_refresh: bool,
    /// Optional account selector configured for the provider.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

/// Optional wire-shaping hints returned alongside resolved provider credentials.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ProviderWireHints {
    /// When `true`, omit `max_output_tokens` from outbound model requests.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub omit_max_output_tokens: bool,
    /// When `true`, always include a non-empty `instructions` field on outbound model requests.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_instructions: bool,
}

/// Resolved provider credentials and transport overrides returned by `auth/resolve`.
#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct AuthResolveResult {
    /// Optional bearer token attached to outbound provider requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// Additional HTTP headers attached to outbound provider requests.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Optional provider API base URL override when no explicit config base URL is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Optional Unix epoch timestamp in seconds when the resolved credential expires.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// Optional wire-shaping hints for the resolved backend.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wire_hints: Option<ProviderWireHints>,
}

impl fmt::Debug for AuthResolveResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let token = self.token.as_ref().map(|_| "<redacted>");
        f.debug_struct("AuthResolveResult")
            .field("token", &token)
            .field("headers", &RedactedHeaders(&self.headers))
            .field("base_url", &self.base_url)
            .field("expires_at", &self.expires_at)
            .field("wire_hints", &self.wire_hints)
            .finish()
    }
}

struct RedactedHeaders<'a>(&'a BTreeMap<String, String>);

impl fmt::Debug for RedactedHeaders<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.0.keys().map(|k| (k, &"<redacted>")))
            .finish()
    }
}

/// Parameters for the `auth/login` host request.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct AuthLoginParams {
    /// Optional configured provider name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Optional account selector.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Optional login flow selector supported by the auth plugin (for example `"device"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// When `true`, do not automatically open a local browser window during login.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_browser: bool,
}

/// Parameters for the `auth/challenge` plugin-to-host notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct AuthChallengeParams {
    /// Human-readable instructions for completing the interactive authentication challenge.
    pub message: String,
    /// Optional verification URL the user should open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_url: Option<String>,
    /// Optional one-time user verification code to enter at [`Self::verification_url`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_code: Option<String>,
    /// Optional challenge lifetime in seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_in_secs: Option<u64>,
}

/// Result returned by a plugin in response to `auth/login`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct AuthLoginResult {
    /// Whether authentication succeeded.
    pub authenticated: bool,
    /// Optional stable account identifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// Optional human-readable account label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    /// Optional Unix epoch timestamp in seconds when the credential expires.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// Optional human-readable completion message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Parameters for account-scoped `auth/status` and `auth/logout` host requests.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct AuthAccountParams {
    /// Optional configured provider name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Optional account selector.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

/// Result returned by a plugin in response to `auth/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct AuthStatusResult {
    /// Whether valid credentials are currently available.
    pub authenticated: bool,
    /// Optional stable account identifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// Optional human-readable account label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    /// Optional Unix epoch timestamp in seconds when the credential expires.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// Optional human-readable status detail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Result returned by a plugin in response to `auth/logout`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct AuthLogoutResult {
    /// Whether stored credentials were cleared.
    pub logged_out: bool,
    /// Optional human-readable completion message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}
