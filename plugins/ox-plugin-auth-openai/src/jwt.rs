//! Unverified JWT payload decoder for OpenAI OAuth tokens.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::Value;
use thiserror::Error;

const OPENAI_AUTH_CLAIM: &str = "https://api.openai.com/auth";
const OPENAI_PROFILE_CLAIM: &str = "https://api.openai.com/profile";

/// Non-sensitive identity claims extracted from an OpenAI OAuth JWT payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JwtClaims {
    /// `ChatGPT` account identifier (`chatgpt_account_id`).
    pub(crate) account_id: String,
    /// Optional account email address.
    pub(crate) email: Option<String>,
    /// Optional `ChatGPT` subscription plan type (for example `plus`, `pro`, `team`).
    pub(crate) plan_type: Option<String>,
}

/// Errors returned while decoding JWT claims.
#[derive(Debug, Error, PartialEq, Eq)]
pub(crate) enum JwtError {
    /// Token did not have three dot-separated JWT segments.
    #[error("malformed JWT: expected three dot-separated segments")]
    MalformedFormat,
    /// Payload segment was not valid base64url.
    #[error("invalid JWT payload base64url encoding: {0}")]
    InvalidBase64(String),
    /// Decoded payload was not a valid JSON object.
    #[error("invalid JWT payload JSON: {0}")]
    InvalidJson(String),
    /// Required `chatgpt_account_id` claim was absent or empty.
    #[error("JWT payload missing `{OPENAI_AUTH_CLAIM}.chatgpt_account_id` claim")]
    MissingAccountId,
}

/// Extracts [`JwtClaims`] from the payload segment of `token` without verifying the signature.
///
/// OpenAI OAuth tokens are received directly over TLS from the issuer token endpoint, so
/// unverified claim extraction is used solely to obtain the account routing header and display
/// metadata.
pub(crate) fn extract_claims(token: &str) -> Result<JwtClaims, JwtError> {
    let mut parts = token.split('.');
    let _header = parts.next().ok_or(JwtError::MalformedFormat)?;
    let payload_b64 = parts.next().ok_or(JwtError::MalformedFormat)?;
    let _signature = parts.next().ok_or(JwtError::MalformedFormat)?;
    if parts.next().is_some() || payload_b64.is_empty() {
        return Err(JwtError::MalformedFormat);
    }

    let decoded = URL_SAFE_NO_PAD
        .decode(payload_b64.trim_end_matches('='))
        .map_err(|err| JwtError::InvalidBase64(err.to_string()))?;
    let payload: Value =
        serde_json::from_slice(&decoded).map_err(|err| JwtError::InvalidJson(err.to_string()))?;

    let auth_obj = payload.get(OPENAI_AUTH_CLAIM).and_then(Value::as_object);
    let account_id = auth_obj
        .and_then(|obj| non_empty_string(obj.get("chatgpt_account_id")))
        .ok_or(JwtError::MissingAccountId)?;

    let plan_type = auth_obj.and_then(|obj| non_empty_string(obj.get("chatgpt_plan_type")));
    let email = payload
        .get(OPENAI_PROFILE_CLAIM)
        .and_then(Value::as_object)
        .and_then(|obj| non_empty_string(obj.get("email")))
        .or_else(|| non_empty_string(payload.get("email")));

    Ok(JwtClaims {
        account_id,
        email,
        plan_type,
    })
}

/// Formats an optional human-readable account label from email and plan metadata.
pub(crate) fn format_account_label(email: Option<&str>, plan_type: Option<&str>) -> Option<String> {
    match (
        email.map(str::trim).filter(|s| !s.is_empty()),
        plan_type.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(email), Some(plan)) => Some(format!("{email} ({plan})")),
        (Some(email), None) => Some(email.to_owned()),
        (None, Some(plan)) => Some(plan.to_owned()),
        (None, None) => None,
    }
}

fn non_empty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use serde_json::json;

    use super::{JwtClaims, JwtError, extract_claims, format_account_label};

    fn make_jwt(payload: &serde_json::Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        let body = URL_SAFE_NO_PAD.encode(payload.to_string());
        format!("{header}.{body}.sig")
    }

    #[test]
    fn extract_claims_reads_account_id_email_and_plan() {
        let token = make_jwt(&json!({
            "email": "user@example.com",
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_12345",
                "chatgpt_plan_type": "plus"
            }
        }));

        let claims = extract_claims(&token).expect("claims should decode");
        assert_eq!(
            claims,
            JwtClaims {
                account_id: "acct_12345".to_owned(),
                email: Some("user@example.com".to_owned()),
                plan_type: Some("plus".to_owned()),
            }
        );
        assert_eq!(
            format_account_label(claims.email.as_deref(), claims.plan_type.as_deref()),
            Some("user@example.com (plus)".to_owned())
        );
    }

    #[test]
    fn extract_claims_reads_nested_profile_email() {
        let token = make_jwt(&json!({
            "https://api.openai.com/profile": {
                "email": "nested@example.com"
            },
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_nested"
            }
        }));

        let claims = extract_claims(&token).expect("claims should decode");
        assert_eq!(claims.account_id, "acct_nested");
        assert_eq!(claims.email.as_deref(), Some("nested@example.com"));
        assert_eq!(claims.plan_type, None);
    }

    #[test]
    fn extract_claims_errors_when_account_id_missing_or_malformed() {
        let missing = make_jwt(&json!({
            "email": "user@example.com",
            "https://api.openai.com/auth": {
                "chatgpt_plan_type": "pro"
            }
        }));
        assert_eq!(extract_claims(&missing), Err(JwtError::MissingAccountId));
        assert_eq!(extract_claims("not-a-jwt"), Err(JwtError::MalformedFormat));
    }
}
