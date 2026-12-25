//! SQLite session and stats storage diagnostics.

use std::env;
use std::ffi::OsStr;
use std::path::PathBuf;

use ox_core::plugin::PluginConfig;
use ox_core::session::SessionStore;
use ox_core::sqlite::{SqliteInspection, inspect_sqlite};
use ox_sys::xdg;

use super::{CheckStatus, DiagnosticCheck};
use crate::sessions::{format_byte_size, resolve_session_db_path};
use crate::workspace::fold_configured_plugins;

pub(super) const SQLITE_WAL_WARN_BYTES: u64 = 64 * 1024 * 1024;
pub(super) const EXPECTED_STATS_SCHEMA_VERSION: u32 = 2;

pub(super) fn check_session_storage(override_path: Option<PathBuf>) -> DiagnosticCheck {
    let path = match resolve_session_db_path(override_path) {
        Ok(path) => path,
        Err(err) => {
            return DiagnosticCheck {
                name: "storage:sessions.db".to_owned(),
                status: CheckStatus::Warn,
                summary: "could not resolve sessions.db path".to_owned(),
                details: vec![err.to_string()],
            };
        }
    };
    let inspection = SessionStore::inspect(&path);
    storage_check_from_inspection_with_wal_threshold(
        "storage:sessions.db",
        &inspection,
        SQLITE_WAL_WARN_BYTES,
        Some("run `ox sessions vacuum` to checkpoint and truncate the WAL sidecar"),
    )
}

pub(super) fn check_stats_storage(
    override_path: Option<PathBuf>,
    configured_plugins: &[PluginConfig],
) -> DiagnosticCheck {
    let env_path = env::var_os("OX_STATS_DB");
    let Some(path) = resolve_stats_db_path(override_path, configured_plugins, env_path.as_deref())
    else {
        return DiagnosticCheck {
            name: "storage:stats.db".to_owned(),
            status: CheckStatus::Warn,
            summary: "could not resolve stats.db path".to_owned(),
            details: vec!["neither XDG_STATE_HOME nor HOME is set".to_owned()],
        };
    };

    let inspection = inspect_sqlite(&path, EXPECTED_STATS_SCHEMA_VERSION);
    storage_check_from_inspection_with_wal_threshold(
        "storage:stats.db",
        &inspection,
        SQLITE_WAL_WARN_BYTES,
        Some("checkpoint the WAL sidecar (`PRAGMA wal_checkpoint(TRUNCATE)`)"),
    )
}

pub(super) fn resolve_stats_db_path(
    override_path: Option<PathBuf>,
    configured_plugins: &[PluginConfig],
    env_path: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(path) = override_path {
        return Some(path);
    }

    let stats_plugin = fold_configured_plugins(configured_plugins)
        .into_iter()
        .find(|plugin| plugin.name == "stats" && plugin.is_enabled());

    if let Some(config_path) = stats_plugin
        .as_ref()
        .and_then(|plugin| plugin.config.get("db_path"))
        .and_then(serde_json::Value::as_str)
        .filter(|path| !path.is_empty())
    {
        return Some(PathBuf::from(config_path));
    }

    let effective_env = stats_plugin
        .as_ref()
        .and_then(|plugin| plugin.env.get("OX_STATS_DB").map(OsStr::new))
        .or(env_path);
    if let Some(path) = effective_env.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(path));
    }

    default_stats_db_path()
}

pub(super) fn default_stats_db_path() -> Option<PathBuf> {
    xdg::state_home().map(|dir| dir.join("ox").join("stats.db"))
}

pub(super) fn storage_check_from_inspection_with_wal_threshold(
    name: &str,
    inspection: &SqliteInspection,
    wal_warn_threshold_bytes: u64,
    remediation_hint: Option<&str>,
) -> DiagnosticCheck {
    let mut details = vec![format!("path: {}", inspection.path.display())];

    if !inspection.exists && inspection.error.is_none() {
        return DiagnosticCheck {
            name: name.to_owned(),
            status: CheckStatus::Pass,
            summary: "not yet created".to_owned(),
            details,
        };
    }

    if let Some(err) = &inspection.error {
        details.push(err.clone());
        return DiagnosticCheck {
            name: name.to_owned(),
            status: CheckStatus::Fail,
            summary: "database inspection failed".to_owned(),
            details,
        };
    }

    if !inspection.integrity_ok {
        return DiagnosticCheck {
            name: name.to_owned(),
            status: CheckStatus::Fail,
            summary: "SQLite integrity check failed".to_owned(),
            details,
        };
    }

    if let Some(version) = inspection.schema_version
        && version > inspection.max_supported_version
    {
        details.push(format!(
            "schema version {version} exceeds max supported {}",
            inspection.max_supported_version
        ));
        return DiagnosticCheck {
            name: name.to_owned(),
            status: CheckStatus::Fail,
            summary: format!("unsupported schema version v{version}"),
            details,
        };
    }

    let version_label = inspection
        .schema_version
        .map_or_else(|| "unknown".to_owned(), |v| format!("v{v}"));
    if inspection.wal_size_bytes >= wal_warn_threshold_bytes {
        let wal_label = format_byte_size(inspection.wal_size_bytes);
        let threshold_label = format_byte_size(wal_warn_threshold_bytes);
        details.push(format!(
            "WAL sidecar size {wal_label} exceeds threshold {threshold_label}"
        ));
        if let Some(hint) = remediation_hint {
            details.push(format!("hint: {hint}"));
        }
        return DiagnosticCheck {
            name: name.to_owned(),
            status: CheckStatus::Warn,
            summary: format!(
                "large WAL sidecar (schema {version_label}, {} bytes, wal {} bytes; wal threshold {threshold_label})",
                inspection.size_bytes, inspection.wal_size_bytes
            ),
            details,
        };
    }

    DiagnosticCheck {
        name: name.to_owned(),
        status: CheckStatus::Pass,
        summary: format!(
            "ok (schema {version_label}, {} bytes, wal {} bytes)",
            inspection.size_bytes, inspection.wal_size_bytes
        ),
        details,
    }
}
