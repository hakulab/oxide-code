//! OAuth endpoint URL and loopback host validation helpers.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use url::Url;

/// Validates that `raw` is a syntactically valid `https://` URL, or a loopback `http://` URL
/// (`localhost`, `127.0.0.1`, `[::1]`) when `allow_loopback_http` is `true`.
pub fn validate_endpoint_url(raw: &str, allow_loopback_http: bool) -> Result<Url, String> {
    let url = Url::parse(raw.trim()).map_err(|err| err.to_string())?;
    match url.scheme() {
        "https" => Ok(url),
        "http" if allow_loopback_http && is_loopback_url(&url) => Ok(url),
        "http" if is_loopback_url(&url) => Err(
            "loopback http:// OAuth endpoints are only permitted for loopback http:// servers"
                .to_owned(),
        ),
        "http" => Err(
            "plain HTTP is only permitted for loopback hosts (localhost, 127.0.0.1, [::1])"
                .to_owned(),
        ),
        other => Err(format!("unsupported URL scheme `{other}`")),
    }
}

/// Returns whether `url` targets a loopback host (`localhost`, `127.0.0.1`, or `[::1]`).
pub fn is_loopback_url(url: &Url) -> bool {
    url.host_str().is_some_and(is_loopback_host)
}

/// Returns whether `host` is a loopback address (`localhost`, `127.0.0.1`, `::1`, or `[::1]`).
pub fn is_loopback_host(host: &str) -> bool {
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
    use url::Url;

    use super::{is_loopback_host, is_loopback_url, validate_endpoint_url};

    #[test]
    fn validate_endpoint_url_enforces_https_and_loopback_policy() {
        assert!(validate_endpoint_url("https://auth.example.com/authorize", false).is_ok());
        assert!(validate_endpoint_url("http://127.0.0.1:8080/token", true).is_ok());
        assert!(validate_endpoint_url("http://localhost:3000/token", true).is_ok());
        assert!(validate_endpoint_url("http://[::1]:3000/token", true).is_ok());

        for loopback in [
            "http://127.0.0.1:8080/token",
            "http://localhost:3000/token",
            "http://[::1]:3000/token",
        ] {
            let err = validate_endpoint_url(loopback, false)
                .expect_err("loopback http must be rejected when allow_loopback_http is false");
            assert!(err.contains("loopback http://"), "{loopback}: {err}");
        }

        let err = validate_endpoint_url("http://auth.example.com/token", true)
            .expect_err("non-loopback http must be rejected");
        assert!(err.contains("loopback"), "{err}");

        let err = validate_endpoint_url("ftp://auth.example.com/token", true)
            .expect_err("non-http scheme must be rejected");
        assert!(err.contains("unsupported URL scheme"), "{err}");
    }

    #[test]
    fn is_loopback_url_and_host_classify_loopback_and_non_loopback_targets() {
        for host in ["localhost", "LOCALHOST", "127.0.0.1", "::1", "[::1]"] {
            assert!(is_loopback_host(host), "expected loopback: {host}");
        }
        for host in ["0.0.0.0", "127.0.0.2", "example.com", ""] {
            assert!(!is_loopback_host(host), "expected non-loopback: {host}");
        }

        assert!(is_loopback_url(
            &Url::parse("http://127.0.0.1:8080").expect("valid url")
        ));
        assert!(!is_loopback_url(
            &Url::parse("https://example.com").expect("valid url")
        ));
    }
}
