//! TLS certificate, credential file, and proxy environment diagnostics.

use std::env;

use ox_core::client::validate_ca_cert_file;
use ox_core::config::LoadedConfig;

use super::{CheckStatus, DiagnosticCheck};

const PROXY_ENV_VARS: &[&str] = &[
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

pub(super) fn check_tls_proxy(loaded_config: Option<&LoadedConfig>) -> DiagnosticCheck {
    check_tls_proxy_with_env(loaded_config, |var| env::var(var).ok())
}

pub(super) fn check_tls_proxy_with_env(
    loaded_config: Option<&LoadedConfig>,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> DiagnosticCheck {
    let mut has_fail = false;
    let mut has_warn = false;
    let mut details = Vec::new();
    let mut cert_count = 0usize;

    for var in PROXY_ENV_VARS {
        if let Some(val) = env_lookup(var)
            && !val.trim().is_empty()
        {
            let display = if var.eq_ignore_ascii_case("NO_PROXY") {
                val
            } else {
                redact_proxy_url(&val)
            };
            details.push(format!("env {var}={display}"));
        }
    }

    if let Some(loaded) = loaded_config {
        for (provider_name, provider) in &loaded.config.providers {
            for cert_path in &provider.extra_ca_certs {
                match validate_ca_cert_file(cert_path) {
                    Ok(count) => {
                        cert_count += count;
                        details.push(format!(
                            "provider `{provider_name}` CA bundle {}: {count} cert(s)",
                            cert_path.display()
                        ));
                    }
                    Err(err) => {
                        has_fail = true;
                        details.push(format!("provider `{provider_name}`: {err}"));
                    }
                }
            }

            if let Some(key_file) = &provider.api_key_file {
                match std::fs::read_to_string(key_file) {
                    Ok(content) if content.trim().is_empty() => {
                        has_warn = true;
                        details.push(format!(
                            "provider `{provider_name}` api_key_file {} is empty",
                            key_file.display()
                        ));
                    }
                    Ok(_) => {
                        details.push(format!(
                            "provider `{provider_name}` api_key_file {} is readable",
                            key_file.display()
                        ));
                    }
                    Err(err) => {
                        has_fail = true;
                        details.push(format!(
                            "provider `{provider_name}` api_key_file {} is unreadable: {err}",
                            key_file.display()
                        ));
                    }
                }
            }

            if provider.auth_command.is_some() {
                details.push(format!(
                    "provider `{provider_name}` auth_command configured (not executed offline)"
                ));
            }

            match provider.resolve_proxy_url() {
                Ok(Some(url)) => {
                    let redacted = redact_proxy_url(&url);
                    details.push(format!("provider `{provider_name}` proxy={redacted}"));
                }
                Ok(None) => {}
                Err(err) => {
                    has_fail = true;
                    details.push(format!("provider `{provider_name}`: {err}"));
                }
            }
        }
    }

    let status = if has_fail {
        CheckStatus::Fail
    } else if has_warn {
        CheckStatus::Warn
    } else {
        CheckStatus::Pass
    };

    let summary = if has_fail {
        "TLS, proxy, or credential file validation failed".to_owned()
    } else if has_warn {
        "TLS and proxy configuration has warnings".to_owned()
    } else if cert_count > 0 {
        format!("{cert_count} extra CA certificate(s) validated")
    } else {
        "default TLS roots and proxy settings ok".to_owned()
    };

    DiagnosticCheck {
        name: "tls_proxy".to_owned(),
        status,
        summary,
        details,
    }
}

/// Redacts embedded `user:pass@` authority credentials in a proxy URL to `[REDACTED]@`.
pub(super) fn redact_proxy_url(raw: &str) -> String {
    let (prefix, rest) = match raw.find("://") {
        Some(idx) => (&raw[..idx + 3], &raw[idx + 3..]),
        None => ("", raw),
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let suffix = &rest[authority_end..];

    match authority.rfind('@') {
        Some(at_idx) => format!("{prefix}[REDACTED]@{}{suffix}", &authority[at_idx + 1..]),
        None => raw.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use indoc::formatdoc;
    use ox_core::config::Config;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn check_tls_proxy_validates_and_redacts_provider_proxy_settings() {
        let dir = TempDir::new().expect("tempdir");
        let valid_proxy_file = dir.path().join("valid-proxy.url");
        std::fs::write(
            &valid_proxy_file,
            "http://bob:file-secret@file-proxy.example.invalid:8080\n",
        )
        .expect("write valid proxy file");
        let empty_proxy_file = dir.path().join("empty-proxy.url");
        std::fs::write(&empty_proxy_file, "  \n ").expect("write empty proxy file");
        let bad_proxy_file = dir.path().join("bad-proxy.url");
        std::fs::write(
            &bad_proxy_file,
            "socks5://carol:bad-secret@socks.example.invalid:1080\n",
        )
        .expect("write bad proxy file");
        let missing_proxy_file = dir.path().join("missing-proxy.url");

        let make_loaded = |toml_body: String| -> LoadedConfig {
            let cfg_path = dir.path().join("config.toml");
            std::fs::write(&cfg_path, toml_body).expect("write config");
            Config::load_from_file(&cfg_path, &[]).expect("load config")
        };

        let valid_file_str = valid_proxy_file.display();
        let empty_file_str = empty_proxy_file.display();
        let bad_file_str = bad_proxy_file.display();
        let missing_file_str = missing_proxy_file.display();

        let cases = [
            (
                "valid inline proxy_url redacts credentials",
                make_loaded(formatdoc! {r#"
                    [providers.corp]
                    wire = "openai"
                    proxy_url = "http://alice:inline-secret@proxy.example.invalid:8443"
                "#}),
                CheckStatus::Pass,
                "provider `corp` proxy=http://[REDACTED]@proxy.example.invalid:8443/",
                Some("inline-secret"),
            ),
            (
                "valid proxy_url_file redacts credentials",
                make_loaded(formatdoc! {r#"
                    [providers.corp]
                    wire = "openai"
                    proxy_url_file = "{valid_file_str}"
                "#}),
                CheckStatus::Pass,
                "provider `corp` proxy=http://[REDACTED]@file-proxy.example.invalid:8080/",
                Some("file-secret"),
            ),
            (
                "missing proxy_url_file fails",
                make_loaded(formatdoc! {r#"
                    [providers.corp]
                    wire = "openai"
                    proxy_url_file = "{missing_file_str}"
                "#}),
                CheckStatus::Fail,
                "failed to read proxy URL file",
                None,
            ),
            (
                "empty proxy_url_file fails",
                make_loaded(formatdoc! {r#"
                    [providers.corp]
                    wire = "openai"
                    proxy_url_file = "{empty_file_str}"
                "#}),
                CheckStatus::Fail,
                "must be non-empty",
                None,
            ),
            (
                "invalid scheme proxy_url_file fails without leaking credentials",
                make_loaded(formatdoc! {r#"
                    [providers.corp]
                    wire = "openai"
                    proxy_url_file = "{bad_file_str}"
                "#}),
                CheckStatus::Fail,
                "must be a valid http:// or https:// URL",
                Some("bad-secret"),
            ),
        ];

        for (label, loaded, expected_status, expected_detail, forbidden) in cases {
            let check = check_tls_proxy_with_env(Some(&loaded), |_| None);
            assert_eq!(check.status, expected_status, "case `{label}` status");
            let joined = check.details.join("\n");
            assert!(
                joined.contains(expected_detail),
                "case `{label}` missing `{expected_detail}` in:\n{joined}"
            );
            if let Some(secret) = forbidden {
                assert!(
                    !joined.contains(secret),
                    "case `{label}` leaked `{secret}` in:\n{joined}"
                );
            }
        }
    }
}
