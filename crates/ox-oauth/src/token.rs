//! OAuth token timing, proactive refresh window, and form-encoding helpers.

use std::time::{SystemTime, UNIX_EPOCH};

use url::form_urlencoded::Serializer;

/// Default upper bound in seconds for the proactive refresh window.
pub const MAX_PROACTIVE_REFRESH_WINDOW_SECS: i64 = 60;

/// Lower bound in seconds for the proactive refresh window of short-lived tokens.
pub const MIN_PROACTIVE_REFRESH_WINDOW_SECS: i64 = 1;

/// Returns the current Unix epoch timestamp in seconds.
pub fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

/// Returns whether a token with `expires_at`, `ttl_secs`, and `has_refresh_token` should be
/// refreshed at `now_secs`.
///
/// Tokens without an expiry never trigger a refresh. Non-refreshable tokens are reused until exact
/// expiry (`now_secs >= expires_at`), while refreshable tokens refresh proactively within the
/// computed refresh window (`min(max_window_secs, ttl / 2)`).
pub fn needs_refresh(
    expires_at: Option<i64>,
    ttl_secs: Option<u64>,
    has_refresh_token: bool,
    now_secs: i64,
    max_window_secs: i64,
) -> bool {
    let Some(expires_at) = expires_at else {
        return false;
    };
    if !has_refresh_token {
        return now_secs >= expires_at;
    }
    let window = proactive_refresh_window_secs(ttl_secs, max_window_secs);
    now_secs >= expires_at.saturating_sub(window)
}

/// Computes the proactive refresh window (`min(max_window_secs, ttl / 2)` clamped to at least
/// [`MIN_PROACTIVE_REFRESH_WINDOW_SECS`]).
///
/// Falls back to `max_window_secs` when `ttl_secs` is absent or zero.
fn proactive_refresh_window_secs(ttl_secs: Option<u64>, max_window_secs: i64) -> i64 {
    let max_window = max_window_secs.max(MIN_PROACTIVE_REFRESH_WINDOW_SECS);
    let Some(ttl) = ttl_secs.filter(|&secs| secs > 0) else {
        return max_window;
    };
    let half = i64::try_from(ttl / 2).unwrap_or(max_window);
    half.clamp(MIN_PROACTIVE_REFRESH_WINDOW_SECS, max_window)
}

/// Encodes `pairs` as an `application/x-www-form-urlencoded` body.
pub fn encode_form_urlencoded(pairs: &[(&str, &str)]) -> String {
    let mut serializer = Serializer::new(String::new());
    _ = serializer.extend_pairs(pairs.iter().copied());
    serializer.finish()
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_PROACTIVE_REFRESH_WINDOW_SECS, MIN_PROACTIVE_REFRESH_WINDOW_SECS,
        encode_form_urlencoded, needs_refresh, proactive_refresh_window_secs, unix_now_secs,
    };

    #[test]
    fn unix_now_secs_returns_positive_epoch_timestamp() {
        assert!(unix_now_secs() > 1_700_000_000);
    }

    #[test]
    fn needs_refresh_handles_no_expiry_non_refreshable_and_proactive_window() {
        assert!(!needs_refresh(None, None, true, 1_000, 60));

        // Non-refreshable token stays usable until exact expiry.
        assert!(!needs_refresh(Some(1_010), Some(60), false, 1_000, 60));
        assert!(needs_refresh(Some(1_010), Some(60), false, 1_010, 60));

        // Refreshable short-lived token (ttl = 20s -> window = 10s).
        assert!(!needs_refresh(Some(1_020), Some(20), true, 1_009, 60));
        assert!(needs_refresh(Some(1_020), Some(20), true, 1_010, 60));
    }

    #[test]
    fn proactive_refresh_window_clamps_to_bounds() {
        assert_eq!(
            proactive_refresh_window_secs(None, MAX_PROACTIVE_REFRESH_WINDOW_SECS),
            MAX_PROACTIVE_REFRESH_WINDOW_SECS
        );
        assert_eq!(
            proactive_refresh_window_secs(Some(0), MAX_PROACTIVE_REFRESH_WINDOW_SECS),
            MAX_PROACTIVE_REFRESH_WINDOW_SECS
        );
        assert_eq!(
            proactive_refresh_window_secs(Some(1), MAX_PROACTIVE_REFRESH_WINDOW_SECS),
            MIN_PROACTIVE_REFRESH_WINDOW_SECS
        );
        assert_eq!(
            proactive_refresh_window_secs(Some(20), MAX_PROACTIVE_REFRESH_WINDOW_SECS),
            10
        );
        assert_eq!(
            proactive_refresh_window_secs(Some(3600), MAX_PROACTIVE_REFRESH_WINDOW_SECS),
            60
        );
        assert_eq!(proactive_refresh_window_secs(Some(3600), 300), 300);
    }

    #[test]
    fn encode_form_urlencoded_encodes_pairs_and_special_characters() {
        let encoded = encode_form_urlencoded(&[
            ("grant_type", "authorization_code"),
            ("redirect_uri", "http://127.0.0.1:8080/callback"),
            ("scope", "openid profile"),
        ]);
        assert_eq!(
            encoded,
            concat!(
                "grant_type=authorization_code&redirect_uri=http%3A%2F%2F127.0.0.1%3A8080%2F",
                "callback&scope=openid+profile"
            )
        );
    }
}
