//! Configuration, package, and model catalog diagnostics.

use std::path::{Path, PathBuf};

use ox_core::catalog::{CatalogSources, ModelCatalog};
use ox_core::config::{
    Config, ConfigError, LoadedConfig, PackageOrigin, ProviderConfig, VersionCompatibility,
};

use super::{CheckStatus, DiagnosticCheck};
use crate::runtime::{
    ConfigSource, catalog_sources, format_catalog_error, is_empty_dir_fallback,
    resolve_config_source, user_catalog_path_from_config,
};

pub(super) fn check_config_with_bundled(
    config_path: Option<PathBuf>,
    default_config_path: Option<PathBuf>,
    bundled_packages: &[PathBuf],
    env_lookup: impl Fn(&str) -> Option<String>,
) -> (DiagnosticCheck, Option<LoadedConfig>) {
    let expected_default = default_config_path.clone();
    let Some(source) = resolve_config_source(config_path, default_config_path) else {
        return (missing_config_check(expected_default), None);
    };

    let is_dir_fallback = matches!(source, ConfigSource::Dir(_));
    let display_path = source.path().to_path_buf();

    let loaded = match source.load_with_bundled(bundled_packages) {
        Ok(loaded) => loaded,
        Err(err) => {
            return (
                DiagnosticCheck {
                    name: "config".to_owned(),
                    status: CheckStatus::Fail,
                    summary: format!("failed to load config from {}", display_path.display()),
                    details: vec![err.to_string()],
                },
                None,
            );
        }
    };

    if is_empty_dir_fallback(is_dir_fallback, &loaded) {
        let expected_path = expected_default.unwrap_or_else(|| display_path.join("config.toml"));
        return (
            DiagnosticCheck {
                name: "config".to_owned(),
                status: CheckStatus::Warn,
                summary: format!("no configuration file found in {}", display_path.display()),
                details: vec![format!("expected path: {}", expected_path.display())],
            },
            None,
        );
    }

    let cfg = &loaded.config;
    let mut details: Vec<String> = loaded
        .sources
        .iter()
        .map(|src| format!("source: {}", src.display()))
        .collect();
    let errors = validate_config_references(cfg);

    if !errors.is_empty() {
        details.extend(errors);
        return (
            DiagnosticCheck {
                name: "config".to_owned(),
                status: CheckStatus::Fail,
                summary: format!(
                    "configuration has invalid model / provider references ({})",
                    display_path.display()
                ),
                details,
            },
            Some(loaded),
        );
    }

    let warnings = collect_config_warnings(cfg, &env_lookup);
    let base_summary = format!(
        "loaded {} source(s): {} provider(s), {} model(s), {} profile(s)",
        loaded.sources.len(),
        cfg.providers.len(),
        cfg.models.len(),
        cfg.profiles.len(),
    );
    let (status, summary) = if warnings.is_empty() {
        (CheckStatus::Pass, base_summary)
    } else {
        let warning_count = warnings.len();
        details.extend(warnings);
        (
            CheckStatus::Warn,
            format!("{base_summary} with {warning_count} warning(s)"),
        )
    };
    (
        DiagnosticCheck {
            name: "config".to_owned(),
            status,
            summary,
            details,
        },
        Some(loaded),
    )
}

pub(super) fn check_packages(
    loaded_config: Option<&LoadedConfig>,
    bundled_err: Option<&ConfigError>,
) -> DiagnosticCheck {
    if let Some(err) = bundled_err {
        return DiagnosticCheck {
            name: "packages".to_owned(),
            status: CheckStatus::Fail,
            summary: "failed to load bundled resource packages".to_owned(),
            details: vec![err.to_string()],
        };
    }

    let packages = loaded_config.map_or(&[][..], |loaded| loaded.package_roots.as_slice());
    let mut details = Vec::new();
    let mut warnings = 0usize;

    for pkg in packages {
        let origin = match pkg.origin {
            PackageOrigin::Bundled => "bundled",
            PackageOrigin::Explicit => "package_root",
        };
        let version = pkg
            .manifest
            .version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(|v| format!(" v{v}"))
            .unwrap_or_default();
        details.push(format!(
            "{origin}: {}{version} ({})",
            pkg.name,
            pkg.root.display()
        ));

        match pkg.manifest.check_min_ox_version(env!("CARGO_PKG_VERSION")) {
            VersionCompatibility::Compatible => {}
            VersionCompatibility::TooOld { required, current } => {
                warnings += 1;
                details.push(format!(
                    "warning: package `{}` requires ox >= {required} (running {current})",
                    pkg.name
                ));
            }
            VersionCompatibility::InvalidRequirement(raw) => {
                warnings += 1;
                details.push(format!(
                    "warning: package `{}` has invalid min_ox_version `{raw}`",
                    pkg.name
                ));
            }
        }
    }

    if warnings == 0 {
        DiagnosticCheck {
            name: "packages".to_owned(),
            status: CheckStatus::Pass,
            summary: format!("{} package(s) discovered", packages.len()),
            details,
        }
    } else {
        DiagnosticCheck {
            name: "packages".to_owned(),
            status: CheckStatus::Warn,
            summary: format!(
                "{} package(s) discovered with {warnings} warning(s)",
                packages.len()
            ),
            details,
        }
    }
}

pub(super) fn check_models_catalog(
    loaded_config: Option<&LoadedConfig>,
    config_path: Option<&Path>,
    project_root: Option<&Path>,
) -> DiagnosticCheck {
    let user_path = user_catalog_path_from_config(config_path);
    let sources = catalog_sources(user_path.as_deref(), project_root);
    check_models_catalog_with_sources(loaded_config, &sources)
}

pub(super) fn check_models_catalog_with_sources(
    loaded_config: Option<&LoadedConfig>,
    sources: &CatalogSources,
) -> DiagnosticCheck {
    match ModelCatalog::load_layers(sources) {
        Ok(catalog) => {
            if let Some(loaded) = loaded_config
                && let Err(err) = catalog.validate_model_configs(&loaded.config.models)
            {
                return DiagnosticCheck {
                    name: "models_catalog".to_owned(),
                    status: CheckStatus::Fail,
                    summary: "invalid model extends reference".to_owned(),
                    details: vec![format_catalog_error(&err, sources)],
                };
            }
            let mut details = Vec::new();
            if let Some(cache_path) = &sources.cache_path {
                if cache_path.is_file() {
                    details.push(format!("synced catalog cache: {}", cache_path.display()));
                } else {
                    details.push(format!(
                        "synced catalog cache: not found ({}, run `ox models sync` to populate)",
                        cache_path.display()
                    ));
                }
            }
            if let Some(path) = sources.user_path.as_deref().filter(|p| p.is_file()) {
                details.push(format!("user catalog: {}", path.display()));
            }
            if let Some(project_path) = sources.project_path.as_deref().filter(|p| p.is_file()) {
                details.push(format!("project catalog: {}", project_path.display()));
            }
            DiagnosticCheck {
                name: "models_catalog".to_owned(),
                status: CheckStatus::Pass,
                summary: format!("{} model(s) available", catalog.models().count()),
                details,
            }
        }
        Err(err) => DiagnosticCheck {
            name: "models_catalog".to_owned(),
            status: CheckStatus::Fail,
            summary: "failed to load model catalog".to_owned(),
            details: vec![format_catalog_error(&err, sources)],
        },
    }
}

fn missing_config_check(expected_default: Option<PathBuf>) -> DiagnosticCheck {
    let (summary, details) = match expected_default {
        Some(path) => (
            format!("no configuration file found at {}", path.display()),
            Vec::new(),
        ),
        None => (
            "no configuration file found".to_owned(),
            vec![
                "expected path: ~/.config/ox/config.toml (XDG_CONFIG_HOME / HOME unset)".to_owned(),
            ],
        ),
    };
    DiagnosticCheck {
        name: "config".to_owned(),
        status: CheckStatus::Warn,
        summary,
        details,
    }
}

fn validate_config_references(cfg: &Config) -> Vec<String> {
    let mut errors = Vec::new();
    if let Some(default_model) = &cfg.default_model
        && !cfg.models.contains_key(default_model)
    {
        errors.push(format!(
            "default_model `{default_model}` is not defined in [models]"
        ));
    }
    for (model_key, model_cfg) in &cfg.models {
        if !cfg.providers.contains_key(&model_cfg.provider) {
            errors.push(format!(
                "model `{model_key}` references unknown provider `{}`",
                model_cfg.provider
            ));
        }
    }
    errors
}

fn collect_config_warnings(
    cfg: &Config,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    for (provider_name, provider) in &cfg.providers {
        if !provider_has_credential_source(provider, env_lookup) {
            let env_var = provider.wire.fallback_env_var();
            warnings.push(format!(
                "provider `{provider_name}` has no credential source configured \
                 (set `api_key`, `api_key_file`, `auth_plugin`, `auth_command`, an auth header, \
                 or `{env_var}`, or pass `--api-key`)"
            ));
        }
    }
    warnings
}

fn provider_has_credential_source(
    provider: &ProviderConfig,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> bool {
    if provider
        .api_key
        .as_deref()
        .is_some_and(|key| !key.trim().is_empty())
    {
        return true;
    }
    if provider.api_key_file.is_some() {
        return true;
    }
    if provider.configured_auth_plugin().is_some() {
        return true;
    }
    if provider
        .auth_command
        .as_ref()
        .is_some_and(|cmd| cmd.first().is_some_and(|prog| !prog.trim().is_empty()))
    {
        return true;
    }
    if provider.extra_headers.iter().any(|(name, value)| {
        !value.trim().is_empty()
            && provider
                .wire
                .auth_header_names()
                .iter()
                .any(|auth| name.eq_ignore_ascii_case(auth))
    }) {
        return true;
    }
    env_lookup(provider.wire.fallback_env_var()).is_some_and(|val| !val.trim().is_empty())
}
