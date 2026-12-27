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
        "TLS or credential file validation failed".to_owned()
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
