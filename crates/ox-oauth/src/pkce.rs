//! PKCE `S256` verifier / challenge generation, cryptographic random tokens, and constant-time
//! byte comparison.

use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest as _, Sha256};
use thiserror::Error;

/// Failure returned when the OS cryptographic random generator fails.
#[derive(Debug, Error)]
#[error("failed to generate cryptographic random bytes: {0}")]
pub struct RandomError(pub String);

/// Validated PKCE `S256` verifier / challenge pair.
#[derive(Clone, PartialEq, Eq)]
pub struct PkcePair {
    /// High-entropy code verifier.
    pub verifier: String,
    /// Base64url-encoded SHA-256 digest of [`Self::verifier`].
    pub challenge: String,
}

impl fmt::Debug for PkcePair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PkcePair")
            .field("verifier", &"[REDACTED]")
            .field("challenge", &self.challenge)
            .finish()
    }
}

/// Generates a 32-byte CSPRNG PKCE `S256` verifier and challenge pair.
pub fn generate_pkce_pair() -> Result<PkcePair, RandomError> {
    let verifier = generate_random_token()?;
    let challenge = s256_challenge(&verifier);
    Ok(PkcePair {
        verifier,
        challenge,
    })
}

/// Generates a 32-byte CSPRNG base64url-encoded token without padding.
pub fn generate_random_token() -> Result<String, RandomError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|err| RandomError(err.to_string()))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// Computes the base64url-encoded SHA-256 PKCE `S256` challenge for `verifier`.
pub fn s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// Compares two byte slices in constant time with respect to their contents.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::{constant_time_eq, generate_pkce_pair, generate_random_token, s256_challenge};

    #[test]
    fn pkce_pair_generates_valid_s256_and_redacts_verifier_in_debug() {
        let pair = generate_pkce_pair().expect("generate PKCE pair");
        assert_eq!(pair.verifier.len(), 43);
        assert_eq!(pair.challenge.len(), 43);
        assert_ne!(pair.verifier, pair.challenge);
        assert_eq!(pair.challenge, s256_challenge(&pair.verifier));

        let debug = format!("{pair:?}");
        assert!(!debug.contains(&pair.verifier));
        assert!(debug.contains("[REDACTED]"));
        assert!(debug.contains(&pair.challenge));
    }

    #[test]
    fn generate_random_token_returns_distinct_43_char_tokens() {
        let first = generate_random_token().expect("first token");
        let second = generate_random_token().expect("second token");
        assert_eq!(first.len(), 43);
        assert_eq!(second.len(), 43);
        assert_ne!(first, second);
    }

    #[test]
    fn s256_challenge_matches_rfc_7636_test_vector() {
        // RFC 7636 Appendix B test vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(s256_challenge(verifier), expected);
    }

    #[test]
    fn constant_time_eq_compares_equal_mismatched_and_different_lengths() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"abc123", b"abc123"));
        assert!(!constant_time_eq(b"abc123", b"abc124"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }
}
