//! Shared test helpers for `ox-plugin-auth-openai`.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::json;

/// Builds an unsigned JWT containing `chatgpt_account_id`, `email`, and `chatgpt_plan_type`
/// claims matching OpenAI's OAuth token format.
pub(crate) fn make_jwt(account_id: &str, email: &str, plan: &str) -> String {
    let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
    let payload = URL_SAFE_NO_PAD.encode(
        json!({
            "email": email,
            "https://api.openai.com/auth": {
                "chatgpt_account_id": account_id,
                "chatgpt_plan_type": plan,
            }
        })
        .to_string(),
    );
    format!("{header}.{payload}.sig")
}
