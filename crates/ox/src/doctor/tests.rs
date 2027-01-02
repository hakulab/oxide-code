use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use indoc::{formatdoc, indoc};
use ox_core::catalog::CatalogSources;
use ox_core::config::{Config, LoadedConfig, SandboxConfig};
use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent};
use ox_core::plugin::{
    PluginConfig, PluginHookSubscription, PluginServiceState, PluginServiceStatus,
};
use ox_core::sqlite::SqliteInspection;
use ox_core::test_support::TEST_MODEL;
use ox_core::trust::TrustDecision;
use ox_plugin_stats::StatsStore;
use ox_sys::sandbox::{SandboxBackend, SandboxProbe};
use ox_sys::socket::bind_private_unix_listener;
use serde_json::json;
use tempfile::TempDir;

use super::config::{check_config_with_bundled, check_models_catalog_with_sources, check_packages};
use super::daemon::check_daemon_with;
use super::hooks::check_hooks;
use super::network::{check_tls_proxy, check_tls_proxy_with_env, redact_proxy_url};
use super::sandbox::check_sandbox_with_probe;
use super::storage::{
    EXPECTED_STATS_SCHEMA_VERSION, SQLITE_WAL_WARN_BYTES, default_stats_db_path,
    resolve_stats_db_path, storage_check_from_inspection_with_wal_threshold,
};
use super::workspace::{
    MAX_DOCTOR_PLUGIN_PROBES, PluginProbeResult, PluginProbeStatus, check_plugins, check_prompts,
};
use super::{
    CheckStatus, DiagnosticCheck, DoctorArgs, DoctorEnv, DoctorReport, DoctorSummary,
    collect_report_with_env, run_doctor_with_env, write_report,
};
use crate::test_support::{
    DISABLE_OFFICIAL_PLUGINS_TOML, make_fifo, mock_plugin_command, mock_plugin_script,
};

#[tokio::test]
async fn run_doctor_reports_checks_and_json_without_creating_missing_session_db() {
    let dir = TempDir::new().expect("tempdir");
    let workdir = dir.path().join("work");
    std::fs::create_dir_all(&workdir).expect("create workdir");

    let key_file = dir.path().join("api.key");
    std::fs::write(&key_file, "super-secret-token-value\n").expect("write key file");

    let stats_db = dir.path().join("stats.db");
    let session_db = dir.path().join("missing-sessions.db");
    let _store = StatsStore::open(&stats_db).expect("open stats store");

    let shutdown_marker = dir.path().join("doctor-shutdown");
    let config_path = dir.path().join("config.toml");
    let plugin_script = mock_plugin_script();
    let key_file = key_file.display();
    let plugin_script = plugin_script.display();
    let shutdown_marker_path = shutdown_marker.display();
    std::fs::write(
        &config_path,
        formatdoc! {r#"
            default_model = "fast"

            [providers.openai]
            wire = "openai"
            api_key_file = "{key_file}"

            [models.fast]
            provider = "openai"
            model = "{TEST_MODEL}"

            [[plugins]]
            name = "demo"
            command = ["sh", "{plugin_script}", "echo_shutdown", "{shutdown_marker_path}"]

            {DISABLE_OFFICIAL_PLUGINS_TOML}
        "#},
    )
    .expect("write config");

    let args = DoctorArgs {
        config: Some(config_path.clone()),
        cwd: Some(workdir.clone()),
        trust: true,
        session_db: Some(session_db.clone()),
        stats_db: Some(stats_db.clone()),
        json: false,
    };

    let mut human_out = Vec::new();
    run_doctor_with_env(args, &DoctorEnv::isolated(), &mut human_out)
        .await
        .expect("doctor should pass");
    let human = String::from_utf8(human_out).expect("utf8");
    assert!(human.contains("[PASS] environment:"));
    assert!(human.contains("log path:"));
    assert!(human.contains("[PASS] config:"));
    assert!(human.contains("[PASS] plugin:demo:"));
    assert!(human.contains("[PASS] hooks:"));
    assert!(human.contains("[PASS] storage:sessions.db: not yet created"));
    assert!(human.contains("[PASS] storage:stats.db: ok"));
    assert!(!human.contains("super-secret-token-value"));
    assert!(
        !session_db.exists(),
        "doctor must not create missing sessions.db"
    );
    assert!(
        shutdown_marker.exists(),
        "doctor should shut down initialized plugin"
    );

    let mut json_out = Vec::new();
    run_doctor_with_env(
        DoctorArgs {
            config: Some(config_path),
            cwd: Some(workdir),
            trust: true,
            session_db: Some(session_db),
            stats_db: Some(stats_db),
            json: true,
        },
        &DoctorEnv::isolated(),
        &mut json_out,
    )
    .await
    .expect("json doctor should pass");
    let parsed: serde_json::Value = serde_json::from_slice(&json_out).expect("valid json report");
    assert_eq!(parsed["summary"]["fail"], 0);
}

#[tokio::test]
async fn run_doctor_fails_on_invalid_ca_cert_bundle() {
    let dir = TempDir::new().expect("tempdir");
    let workdir = dir.path().join("work");
    std::fs::create_dir_all(&workdir).expect("create workdir");
    let bad_ca = dir.path().join("bad-ca.pem");
    std::fs::write(&bad_ca, "not a valid pem certificate\n").expect("write bad ca");

    let config_path = dir.path().join("config.toml");
    let bad_ca = bad_ca.display();
    std::fs::write(
        &config_path,
        formatdoc! {r#"
            default_model = "fast"

            [providers.openai]
            wire = "openai"
            api_key = "test-key"
            extra_ca_certs = ["{bad_ca}"]

            [models.fast]
            provider = "openai"
            model = "{TEST_MODEL}"

            {DISABLE_OFFICIAL_PLUGINS_TOML}
        "#},
    )
    .expect("write config");

    let session_db = dir.path().join("sessions.db");
    let stats_db = dir.path().join("stats.db");
    let report = collect_report_with_env(
        &DoctorArgs {
            config: Some(config_path.clone()),
            cwd: Some(workdir.clone()),
            trust: true,
            session_db: Some(session_db.clone()),
            stats_db: Some(stats_db.clone()),
            json: false,
        },
        &DoctorEnv::isolated(),
    )
    .await
    .expect("collect report");
    assert!(report.summary.fail >= 1);
    let tls_check = report
        .checks
        .iter()
        .find(|c| c.name == "tls_proxy")
        .expect("tls_proxy check");
    assert_eq!(tls_check.status, CheckStatus::Fail);
    assert!(
        !session_db.exists(),
        "doctor must not create missing sessions.db"
    );
    assert!(
        !stats_db.exists(),
        "doctor must not create missing stats.db"
    );

    let mut out = Vec::new();
    let err = run_doctor_with_env(
        DoctorArgs {
            config: Some(config_path),
            cwd: Some(workdir),
            trust: true,
            session_db: Some(session_db),
            stats_db: Some(stats_db),
            json: false,
        },
        &DoctorEnv::isolated(),
        &mut out,
    )
    .await
    .expect_err("doctor should fail when a check fails");
    assert!(err.to_string().contains("failure(s)"));
}

#[tokio::test]
async fn run_doctor_fails_on_broken_plugin_and_malformed_models_catalog() {
    let dir = TempDir::new().expect("tempdir");
    let workdir = dir.path().join("work");
    let project_ox = workdir.join(".ox");
    std::fs::create_dir_all(&project_ox).expect("create workdir .ox");

    std::fs::write(project_ox.join("models.toml"), "not = [valid toml")
        .expect("write malformed project models.toml");
    let config_path = dir.path().join("config.toml");
    std::fs::write(
        &config_path,
        formatdoc! {r#"
            default_model = "fast"

            [providers.openai]
            wire = "openai"
            api_key = "test-key"

            [models.fast]
            provider = "openai"
            model = "{TEST_MODEL}"

            [[plugins]]
            name = "broken"
            command = ["false"]

            {DISABLE_OFFICIAL_PLUGINS_TOML}
        "#},
    )
    .expect("write config");

    let session_db = dir.path().join("missing-sessions.db");
    let stats_db = dir.path().join("missing-stats.db");
    let report = collect_report_with_env(
        &DoctorArgs {
            config: Some(config_path.clone()),
            cwd: Some(workdir.clone()),
            trust: true,
            session_db: Some(session_db.clone()),
            stats_db: Some(stats_db.clone()),
            json: false,
        },
        &DoctorEnv::isolated(),
    )
    .await
    .expect("collect report");

    let models_check = report
        .checks
        .iter()
        .find(|c| c.name == "models_catalog")
        .expect("models_catalog check");
    assert_eq!(models_check.status, CheckStatus::Fail);

    let plugin_check = report
        .checks
        .iter()
        .find(|c| c.name == "plugin:broken")
        .expect("plugin:broken check");
    assert_eq!(plugin_check.status, CheckStatus::Fail);
    assert!(report.summary.fail >= 2);
    assert!(
        !session_db.exists(),
        "doctor must not create missing sessions.db"
    );
    assert!(
        !stats_db.exists(),
        "doctor must not create missing stats.db"
    );

    let mut out = Vec::new();
    let err = run_doctor_with_env(
        DoctorArgs {
            config: Some(config_path),
            cwd: Some(workdir),
            trust: true,
            session_db: Some(session_db),
            stats_db: Some(stats_db),
            json: false,
        },
        &DoctorEnv::isolated(),
        &mut out,
    )
    .await
    .expect_err("doctor should fail on broken plugin and malformed models.toml");
    assert!(err.to_string().contains("failure(s)"));
}

#[test]
fn check_config_and_write_report_redact_toml_credentials_in_text_and_json() {
    let dir = TempDir::new().expect("tempdir");
    let syntax_secret = "sk-synthetic-doctor-toml-secret-12345";
    let schema_secret = "sk-synthetic-doctor-schema-secret-54321";

    let cases = [
        (
            "syntax error",
            syntax_secret,
            formatdoc! {r#"
                [providers.openai]
                wire = "openai"
                api_key = "{syntax_secret}" trailing_syntax_error
            "#},
            "line 3, column ",
        ),
        (
            "schema error",
            schema_secret,
            formatdoc! {r#"
                [providers.openai]
                wire = "openai"
                auth_command = "helper --token {schema_secret}"
            "#},
            "in `providers.openai.auth_command`",
        ),
    ];

    for (label, secret, contents, expected_context) in cases {
        let config_path = dir.path().join(format!("{}.toml", label.replace(' ', "-")));
        std::fs::write(&config_path, contents).expect("write malformed config");

        let (check, loaded) = check_config(Some(config_path), None);
        assert!(loaded.is_none(), "case `{label}` must fail to load");
        assert_eq!(check.status, CheckStatus::Fail, "case `{label}`");

        let report = DoctorReport {
            checks: vec![check],
            summary: DoctorSummary {
                fail: 1,
                ..DoctorSummary::default()
            },
        };

        for json in [false, true] {
            let mut out = Vec::new();
            write_report(&report, json, &mut out).expect("write doctor report");
            let rendered = String::from_utf8(out).expect("utf-8 doctor output");
            assert!(
                rendered.contains(expected_context),
                "expected `{expected_context}` for case `{label}` (json={json}): {rendered}"
            );
            assert!(
                !rendered.contains(secret),
                "doctor report leaked credential for case `{label}` (json={json}): {rendered}"
            );
        }
    }
}

#[tokio::test]
async fn check_plugins_and_write_report_redact_command_arguments() {
    let secret_arg = "sk-synthetic-plugin-arg-secret-67890";
    let plugin = PluginConfig {
        name: "secret-args".to_owned(),
        command: vec![
            "false".to_owned(),
            "--api-key".to_owned(),
            secret_arg.to_owned(),
        ],
        enabled: None,
        timeout_ms: None,
        startup_timeout_ms: None,
        env: BTreeMap::new(),
        config: serde_json::Value::Null,
    };

    let dir = TempDir::new().expect("tempdir");
    let (checks, _) = check_plugins(&[plugin], dir.path()).await;
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].status, CheckStatus::Fail);

    let report = DoctorReport {
        checks,
        summary: DoctorSummary {
            fail: 1,
            ..DoctorSummary::default()
        },
    };

    for json in [false, true] {
        let mut out = Vec::new();
        write_report(&report, json, &mut out).expect("write doctor report");
        let rendered = String::from_utf8(out).expect("utf-8 doctor output");
        assert!(
            rendered.contains("command: false (2 arg(s) redacted)"),
            "expected redacted plugin command line (json={json}): {rendered}"
        );
        assert!(
            !rendered.contains("--api-key") && !rendered.contains(secret_arg),
            "doctor output leaked plugin command arguments (json={json}): {rendered}"
        );
    }
}

#[tokio::test]
async fn run_doctor_honors_stats_plugin_config_db_path_and_cli_override() {
    let dir = TempDir::new().expect("tempdir");
    let workdir = dir.path().join("work");
    std::fs::create_dir_all(&workdir).expect("create workdir");

    let configured_stats_db = dir.path().join("configured-stats.db");
    let _store = StatsStore::open(&configured_stats_db).expect("open configured stats store");
    let cli_stats_db = dir.path().join("cli-stats.db");
    let session_db = dir.path().join("missing-sessions.db");

    let config_path = dir.path().join("config.toml");
    let configured_stats_db_display = configured_stats_db.display();
    std::fs::write(
        &config_path,
        formatdoc! {r#"
            default_model = "fast"

            [providers.openai]
            wire = "openai"
            api_key = "test-key"

            [models.fast]
            provider = "openai"
            model = "{TEST_MODEL}"

            {DISABLE_OFFICIAL_PLUGINS_TOML}

            [[plugins]]
            name = "stats"
            enabled = true
            config = {{ db_path = "{configured_stats_db_display}" }}
        "#},
    )
    .expect("write config");

    let from_config = collect_report_with_env(
        &DoctorArgs {
            config: Some(config_path.clone()),
            cwd: Some(workdir.clone()),
            trust: true,
            session_db: Some(session_db.clone()),
            stats_db: None,
            json: false,
        },
        &DoctorEnv::isolated(),
    )
    .await
    .expect("collect report with configured stats db");
    let stats_check = from_config
        .checks
        .iter()
        .find(|c| c.name == "storage:stats.db")
        .expect("storage:stats.db check");
    assert_eq!(stats_check.status, CheckStatus::Pass);
    assert!(stats_check.summary.contains("ok"));
    assert!(
        stats_check
            .details
            .contains(&format!("path: {}", configured_stats_db.display()))
    );

    let from_cli = collect_report_with_env(
        &DoctorArgs {
            config: Some(config_path),
            cwd: Some(workdir),
            trust: true,
            session_db: Some(session_db),
            stats_db: Some(cli_stats_db.clone()),
            json: false,
        },
        &DoctorEnv::isolated(),
    )
    .await
    .expect("collect report with --stats-db override");
    let stats_check = from_cli
        .checks
        .iter()
        .find(|c| c.name == "storage:stats.db")
        .expect("storage:stats.db check");
    assert_eq!(stats_check.status, CheckStatus::Pass);
    assert_eq!(stats_check.summary, "not yet created");
    assert!(
        stats_check
            .details
            .contains(&format!("path: {}", cli_stats_db.display()))
    );
    assert!(
        !cli_stats_db.exists(),
        "doctor must not create missing stats.db"
    );
}

#[tokio::test]
async fn collect_report_flags_invalid_inline_plugin_table() {
    let dir = TempDir::new().expect("tempdir");
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(
        &cfg_path,
        indoc! {r#"
            [mcp]
            enabled = "yes"
        "#},
    )
    .expect("write config");

    let report = collect_report_with_env(
        &DoctorArgs {
            config: Some(cfg_path),
            cwd: Some(dir.path().to_path_buf()),
            session_db: Some(dir.path().join("sessions.db")),
            stats_db: Some(dir.path().join("stats.db")),
            ..DoctorArgs::default()
        },
        &DoctorEnv::isolated(),
    )
    .await
    .expect("collect report");

    let inline_check = report
        .checks
        .iter()
        .find(|check| check.name == "plugins:inline")
        .expect("plugins:inline check");
    assert_eq!(inline_check.status, CheckStatus::Fail);
    assert!(
        inline_check
            .details
            .iter()
            .any(|line| line.contains("[mcp].enabled must be a boolean"))
    );
}

#[test]
fn check_config_classifies_valid_unreadable_invalid_and_schema_errors() {
    let dir = TempDir::new().expect("tempdir");

    let valid_path = dir.path().join("valid.toml");
    std::fs::write(
        &valid_path,
        formatdoc! {r#"
            default_model = "fast"

            [providers.openai]
            wire = "openai"
            api_key = "test-key"

            [models.fast]
            provider = "openai"
            model = "{TEST_MODEL}"
        "#},
    )
    .expect("write valid config");

    let invalid_toml_path = dir.path().join("invalid.toml");
    std::fs::write(&invalid_toml_path, "default_model = [unclosed").expect("write invalid toml");

    let bad_refs_path = dir.path().join("bad-refs.toml");
    std::fs::write(
        &bad_refs_path,
        formatdoc! {r#"
            default_model = "ghost"

            [models.fast]
            provider = "missing-provider"
            model = "{TEST_MODEL}"
        "#},
    )
    .expect("write bad-refs config");

    let cases = [
        (
            "valid",
            Some(valid_path),
            CheckStatus::Pass,
            "1 provider(s), 1 model(s)",
            true,
        ),
        (
            "unreadable explicit path",
            Some(dir.path().join("does-not-exist.toml")),
            CheckStatus::Fail,
            "failed to load config",
            false,
        ),
        (
            "invalid toml syntax",
            Some(invalid_toml_path),
            CheckStatus::Fail,
            "failed to load config",
            false,
        ),
        (
            "schema reference errors",
            Some(bad_refs_path),
            CheckStatus::Fail,
            "invalid model / provider references",
            true,
        ),
    ];

    for (label, explicit, expected_status, expected_summary, expect_loaded) in cases {
        let (check, loaded) = check_config(explicit, None);
        assert_eq!(check.status, expected_status, "case `{label}` status");
        assert!(
            check.summary.contains(expected_summary),
            "case `{label}` summary `{}` did not contain `{expected_summary}`",
            check.summary
        );
        assert_eq!(loaded.is_some(), expect_loaded, "case `{label}` loaded");
    }
}

#[test]
fn check_config_reports_expected_path_when_missing() {
    let dir = TempDir::new().expect("tempdir");

    let (unresolved_check, unresolved_loaded) = check_config(None, None);
    assert_eq!(unresolved_check.status, CheckStatus::Warn);
    assert_eq!(unresolved_check.summary, "no configuration file found");
    assert!(
        unresolved_check
            .details
            .iter()
            .any(|line| line.contains("expected path: ~/.config/ox/config.toml"))
    );
    assert!(unresolved_loaded.is_none());

    let missing_default_path = dir.path().join("missing-dir").join("config.toml");
    let (missing_check, missing_loaded) = check_config(None, Some(missing_default_path.clone()));
    assert_eq!(missing_check.status, CheckStatus::Warn);
    assert_eq!(
        missing_check.summary,
        format!(
            "no configuration file found at {}",
            missing_default_path.display()
        )
    );
    assert!(missing_loaded.is_none());

    let empty_dir = dir.path().join("empty-config-dir");
    std::fs::create_dir_all(&empty_dir).expect("create empty config dir");
    let expected_empty_config = empty_dir.join("config.toml");
    let (empty_check, empty_loaded) = check_config(None, Some(expected_empty_config.clone()));
    assert_eq!(empty_check.status, CheckStatus::Warn);
    assert_eq!(
        empty_check.summary,
        format!("no configuration file found in {}", empty_dir.display())
    );
    assert_eq!(
        empty_check.details,
        vec![format!(
            "expected path: {}",
            expected_empty_config.display()
        )]
    );
    assert!(empty_loaded.is_none());
}

#[test]
fn check_config_warns_on_missing_provider_credentials_outside_tls_proxy() {
    let dir = TempDir::new().expect("tempdir");

    let missing_credentials_path = dir.path().join("missing-credentials.toml");
    std::fs::write(
        &missing_credentials_path,
        formatdoc! {r#"
            default_model = "fast"

            [providers.openai]
            wire = "openai"
            api_key = "   "

            [providers.custom]
            wire = "google"
            extra_headers = {{ X-Custom = "value" }}

            [models.fast]
            provider = "openai"
            model = "{TEST_MODEL}"
        "#},
    )
    .expect("write missing credentials config");

    let (warn_check, loaded) = check_config(Some(missing_credentials_path.clone()), None);
    assert_eq!(warn_check.status, CheckStatus::Warn);
    assert!(warn_check.summary.contains("2 warning(s)"));
    assert!(warn_check.details.iter().any(|line| {
        line.contains("provider `openai` has no credential source configured")
            && line.contains("OPENAI_API_KEY")
    }));
    assert!(warn_check.details.iter().any(|line| {
        line.contains("provider `custom` has no credential source configured")
            && line.contains("GEMINI_API_KEY")
    }));

    let tls_check = check_tls_proxy(loaded.as_ref());
    assert_eq!(tls_check.status, CheckStatus::Pass);

    let (env_pass_check, _) = check_config_with_bundled(
        Some(missing_credentials_path.clone()),
        None,
        &[],
        |var| match var {
            "OPENAI_API_KEY" | "GEMINI_API_KEY" => Some("env-token".to_owned()),
            _ => None,
        },
    );
    assert_eq!(env_pass_check.status, CheckStatus::Pass);

    let (blank_env_check, _) =
        check_config_with_bundled(Some(missing_credentials_path), None, &[], |var| match var {
            "OPENAI_API_KEY" => Some("   ".to_owned()),
            "GEMINI_API_KEY" => Some("env-token".to_owned()),
            _ => None,
        });
    assert_eq!(blank_env_check.status, CheckStatus::Warn);
    assert!(blank_env_check.summary.contains("1 warning(s)"));

    let key_file = dir.path().join("api.key");
    std::fs::write(&key_file, "secret\n").expect("write key file");
    let key_file_display = key_file.display();

    let all_credentials_path = dir.path().join("all-credentials.toml");
    std::fs::write(
        &all_credentials_path,
        formatdoc! {r#"
            default_model = "fast"

            [providers.openai_header]
            wire = "openai"
            extra_headers = {{ Authorization = "Bearer token" }}

            [providers.anthropic_header]
            wire = "anthropic"
            extra_headers = {{ x-api-key = "key" }}

            [providers.google_header]
            wire = "google"
            extra_headers = {{ x-goog-api-key = "key" }}

            [providers.file_based]
            wire = "openai"
            api_key_file = "{key_file_display}"

            [providers.plugin_based]
            wire = "openai"
            auth_plugin = "test-auth"

            [providers.cmd_based]
            wire = "anthropic"
            auth_command = ["echo", "token"]

            [models.fast]
            provider = "openai_header"
            model = "{TEST_MODEL}"
        "#},
    )
    .expect("write all credentials config");

    let (pass_check, _) = check_config(Some(all_credentials_path), None);
    assert_eq!(pass_check.status, CheckStatus::Pass);
}

#[test]
fn check_packages_reports_metadata_and_min_ox_version_warnings() {
    let dir = TempDir::new().expect("tempdir");
    let bundled = dir.path().join("bundled");
    let future_pkg = dir.path().join("future-pkg");
    let user_root = dir.path().join("user");

    std::fs::create_dir_all(&bundled).expect("create bundled");
    std::fs::write(
        bundled.join("package.toml"),
        formatdoc! {r#"
            name = "default"
            version = "{}"
            min_ox_version = "{}"
        "#, env!("CARGO_PKG_VERSION"), env!("CARGO_PKG_VERSION")},
    )
    .expect("write bundled manifest");

    std::fs::create_dir_all(&future_pkg).expect("create future pkg");
    std::fs::write(
        future_pkg.join("package.toml"),
        indoc! {r#"
            name = "future"
            version = "9.0.0"
            min_ox_version = "99.0.0"
        "#},
    )
    .expect("write future manifest");

    std::fs::create_dir_all(&user_root).expect("create user root");
    std::fs::write(
        user_root.join("config.toml"),
        format!(r#"package_roots = ["{}"]"#, future_pkg.display()),
    )
    .expect("write user config");

    let ok_loaded =
        Config::load_bundled_only(std::slice::from_ref(&bundled)).expect("load bundled only");
    let ok_check = check_packages(Some(&ok_loaded), None);
    assert_eq!(ok_check.status, CheckStatus::Pass);
    assert_eq!(ok_check.summary, "1 package(s) discovered");
    assert!(ok_check.details[0].contains("bundled: default v"));

    let warn_loaded =
        Config::load_from_dir_with_bundled(&user_root, &[bundled]).expect("load with future pkg");
    let warn_check = check_packages(Some(&warn_loaded), None);
    assert_eq!(warn_check.status, CheckStatus::Warn);
    assert_eq!(
        warn_check.summary,
        "2 package(s) discovered with 1 warning(s)"
    );
    assert!(
        warn_check
            .details
            .iter()
            .any(|line| line.contains("package_root: future v9.0.0"))
    );
    assert!(
        warn_check
            .details
            .iter()
            .any(|line| line.contains("requires ox >= 99.0.0"))
    );
}

#[test]
fn check_models_catalog_fails_on_unknown_extends_target() {
    let dir = TempDir::new().expect("tempdir");
    let config_path = dir.path().join("config.toml");
    std::fs::write(
        &config_path,
        indoc! {r#"
            [providers.relay]
            wire = "openai"

            [models.broken]
            provider = "relay"
            model = "custom-deployment"
            extends = "nonexistent-base"
        "#},
    )
    .expect("write config");
    let loaded = Config::load_from_file(&config_path).expect("load config");
    let sources = CatalogSources {
        cache_path: Some(dir.path().join("missing-cache.toml")),
        user_path: Some(dir.path().join("models.toml")),
        project_path: None,
    };

    let check = check_models_catalog_with_sources(Some(&loaded), &sources);
    assert_eq!(check.status, CheckStatus::Fail);
    assert!(check.details.iter().any(|d| d.contains("nonexistent-base")));
    assert!(check.details.iter().any(|d| d.contains("ox models sync")));
}

#[test]
fn check_models_catalog_reports_cache_present_and_missing_details() {
    let dir = TempDir::new().expect("tempdir");
    let cache_path = dir.path().join("models.toml");
    let sources = CatalogSources {
        cache_path: Some(cache_path.clone()),
        user_path: None,
        project_path: None,
    };

    let missing = check_models_catalog_with_sources(None, &sources);
    assert_eq!(missing.status, CheckStatus::Pass);
    assert!(
        missing
            .details
            .iter()
            .any(|d| d.contains("synced catalog cache: not found"))
    );

    std::fs::write(
        &cache_path,
        indoc! {r#"
            [[models]]
            id = "acme-pro-1"
            provider_wire = "openai"
            context_window = 128000
            max_output_tokens = 16384
        "#},
    )
    .expect("write cache");

    let present = check_models_catalog_with_sources(None, &sources);
    assert_eq!(present.status, CheckStatus::Pass);
    assert!(
        present
            .details
            .iter()
            .any(|d| d.contains(&format!("synced catalog cache: {}", cache_path.display())))
    );
}

#[test]
fn check_prompts_deduplicates_duplicate_roots_and_warns_on_dangling_symlink() {
    let dir = TempDir::new().expect("tempdir");
    let workdir = dir.path().join("repo");
    let project_prompts = workdir.join(".ox").join("prompts");
    std::fs::create_dir_all(&project_prompts).expect("create project prompts");
    std::fs::write(project_prompts.join("instructions.md"), "Override {{cwd}}")
        .expect("write prompt override");

    let user_cfg = dir.path().join("user-cfg");
    std::fs::create_dir_all(&user_cfg).expect("create user cfg");
    std::os::unix::fs::symlink(&project_prompts, user_cfg.join("prompts"))
        .expect("symlink duplicate prompts dir");

    let dedup = check_prompts(None, Some(&user_cfg), &workdir, TrustDecision::Allowed);
    assert_eq!(dedup.status, CheckStatus::Pass);
    assert_eq!(dedup.summary, "1 prompt override(s) valid");

    let dangling_cfg = dir.path().join("dangling-cfg");
    std::fs::create_dir_all(&dangling_cfg).expect("create dangling cfg");
    std::os::unix::fs::symlink(
        dir.path().join("missing-prompts"),
        dangling_cfg.join("prompts"),
    )
    .expect("create dangling prompts symlink");

    let dangling = check_prompts(
        None,
        Some(&dangling_cfg),
        &workdir,
        TrustDecision::Untrusted,
    );
    assert_eq!(dangling.status, CheckStatus::Warn);
    assert!(
        dangling
            .details
            .iter()
            .any(|d| d.contains("dangling prompt directory symlink")),
        "expected dangling symlink detail, got {:?}",
        dangling.details
    );
}

#[tokio::test]
async fn check_plugins_probes_enabled_plugins_concurrently_without_disabled_consuming_slots() {
    let dir = TempDir::new().expect("tempdir");
    let fifo = dir.path().join("probe-barrier.fifo");
    make_fifo(&fifo);
    let shutdown_first = dir.path().join("shutdown-first");
    let shutdown_second = dir.path().join("shutdown-second");

    let mut plugins = vec![plugin_config(
        "first",
        barrier_plugin_command(
            "barrier_wait_init",
            &fifo,
            &shutdown_first,
            "first-manifest",
        ),
    )];
    for idx in 0..MAX_DOCTOR_PLUGIN_PROBES {
        let mut disabled = plugin_config(&format!("disabled-{idx}"), Vec::new());
        disabled.enabled = Some(false);
        plugins.push(disabled);
    }
    plugins.push(plugin_config(
        "second",
        barrier_plugin_command(
            "barrier_signal_shutdown",
            &fifo,
            &shutdown_second,
            "second-manifest",
        ),
    ));

    let (checks, probes) = check_plugins(&plugins, dir.path()).await;

    let check_names: Vec<&str> = checks.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(check_names, vec!["plugin:first", "plugin:second"]);
    assert_eq!(
        checks.iter().map(|c| c.status).collect::<Vec<_>>(),
        vec![CheckStatus::Pass, CheckStatus::Pass]
    );

    let probe_names: Vec<&str> = probes.iter().map(|p| p.config_name.as_str()).collect();
    assert_eq!(probe_names, vec!["first", "second"]);
    assert_eq!(
        probes
            .iter()
            .map(|p| (p.manifest_name.as_deref(), &p.status))
            .collect::<Vec<_>>(),
        vec![
            (Some("first-manifest"), &PluginProbeStatus::Ready),
            (Some("second-manifest"), &PluginProbeStatus::Ready),
        ]
    );
    assert!(
        shutdown_first.exists(),
        "first plugin must be shut down after probe"
    );
    assert!(
        shutdown_second.exists(),
        "second plugin must be shut down after probe"
    );
}

#[tokio::test]
async fn check_plugins_preserves_config_order_across_mixed_outcomes() {
    let dir = TempDir::new().expect("tempdir");
    let fifo = dir.path().join("order-barrier.fifo");
    make_fifo(&fifo);
    let shutdown_slow = dir.path().join("shutdown-slow");
    let shutdown_fast = dir.path().join("shutdown-fast");

    let mut disabled_before = plugin_config("disabled-before", Vec::new());
    disabled_before.enabled = Some(false);
    let mut disabled_middle = plugin_config("disabled-middle", vec!["false".to_owned()]);
    disabled_middle.enabled = Some(false);
    let mut disabled_after = plugin_config("disabled-after", Vec::new());
    disabled_after.enabled = Some(false);

    let plugins = vec![
        plugin_config(
            "first-slow",
            barrier_plugin_command(
                "barrier_wait_init",
                &fifo,
                &shutdown_slow,
                "first-slow-manifest",
            ),
        ),
        disabled_before,
        plugin_config("empty-cmd", Vec::new()),
        plugin_config("broken-exit", vec!["false".to_owned()]),
        disabled_middle,
        plugin_config(
            "last-fast",
            barrier_plugin_command(
                "barrier_signal_shutdown",
                &fifo,
                &shutdown_fast,
                "last-fast-manifest",
            ),
        ),
        disabled_after,
    ];

    let (checks, probes) = check_plugins(&plugins, dir.path()).await;

    let check_summary: Vec<(&str, CheckStatus)> = checks
        .iter()
        .map(|check| (check.name.as_str(), check.status))
        .collect();
    assert_eq!(
        check_summary,
        vec![
            ("plugin:first-slow", CheckStatus::Pass),
            ("plugin:empty-cmd", CheckStatus::Fail),
            ("plugin:broken-exit", CheckStatus::Fail),
            ("plugin:last-fast", CheckStatus::Pass),
        ]
    );
    assert_eq!(checks[1].summary, "plugin command is empty");
    assert_eq!(checks[2].summary, "failed to start or initialize plugin");

    let probe_names: Vec<&str> = probes.iter().map(|p| p.config_name.as_str()).collect();
    assert_eq!(
        probe_names,
        vec!["first-slow", "empty-cmd", "broken-exit", "last-fast"]
    );
    assert_eq!(
        probes[0].manifest_name.as_deref(),
        Some("first-slow-manifest")
    );
    assert_eq!(probes[0].status, PluginProbeStatus::Ready);
    assert_eq!(probes[1].manifest_name, None);
    assert_eq!(
        probes[1].status,
        PluginProbeStatus::Failed("plugin command is empty".to_owned())
    );
    assert_eq!(probes[2].manifest_name, None);
    assert!(matches!(probes[2].status, PluginProbeStatus::Failed(_)));
    assert_eq!(
        probes[3].manifest_name.as_deref(),
        Some("last-fast-manifest")
    );
    assert_eq!(probes[3].status, PluginProbeStatus::Ready);
    assert!(
        shutdown_slow.exists(),
        "first-slow plugin must be shut down after probe"
    );
    assert!(
        shutdown_fast.exists(),
        "last-fast plugin must be shut down after probe"
    );
}

#[tokio::test]
async fn check_plugins_projects_manifest_diagnostics_and_spawns_in_workdir() {
    let dir = TempDir::new().expect("tempdir");
    let workdir = dir.path().join("workspace");
    std::fs::create_dir_all(&workdir).expect("create workdir");
    let pwd_log = dir.path().join("pwd.log");

    let plugins = vec![
        plugin_config("diag", mock_plugin_command("diagnostics", &[])),
        plugin_config("cwd-check", mock_plugin_command("pwd", &[&pwd_log])),
    ];

    let (checks, probes) = check_plugins(&plugins, &workdir).await;

    assert_eq!(probes.len(), 2);
    assert_eq!(probes[0].status, PluginProbeStatus::Ready);
    assert_eq!(probes[1].status, PluginProbeStatus::Ready);

    let projected: Vec<(&str, CheckStatus, &str, &[String])> = checks
        .iter()
        .map(|check| {
            (
                check.name.as_str(),
                check.status,
                check.summary.as_str(),
                check.details.as_slice(),
            )
        })
        .collect();
    let expected_policy_details = vec!["rule a".to_owned(), "rule b".to_owned()];
    let expected_overlay_details = vec!["ignored setting".to_owned()];

    assert_eq!(projected.len(), 9);
    assert_eq!(projected[0].0, "plugin:diag");
    assert_eq!(projected[0].1, CheckStatus::Pass);
    assert_eq!(
        projected[1],
        (
            "plugin:diag:policy",
            CheckStatus::Pass,
            "2 active rule(s)",
            expected_policy_details.as_slice(),
        )
    );
    assert_eq!(
        projected[2],
        (
            "plugin:diag:policy#2",
            CheckStatus::Warn,
            "duplicate policy",
            &[][..],
        )
    );
    assert_eq!(
        projected[3],
        (
            "plugin:diag:overlay",
            CheckStatus::Warn,
            "1 warning",
            expected_overlay_details.as_slice(),
        )
    );
    assert_eq!(
        projected[4],
        (
            "plugin:diag:config",
            CheckStatus::Fail,
            "broken config",
            &[][..],
        )
    );
    assert_eq!(
        projected[5],
        (
            "plugin:diag:future",
            CheckStatus::Warn,
            "new status",
            &[][..],
        )
    );
    assert_eq!(
        projected[6],
        (
            "plugin:diag:diagnostic",
            CheckStatus::Pass,
            "unnamed check",
            &[][..],
        )
    );
    assert_eq!(
        projected[7],
        (
            "plugin:diag:diagnostic#2",
            CheckStatus::Warn,
            "second unnamed check",
            &[][..],
        )
    );
    assert_eq!(projected[8].0, "plugin:cwd-check");
    assert_eq!(projected[8].1, CheckStatus::Pass);

    let recorded_pwd = std::fs::read_to_string(&pwd_log).expect("read pwd.log");
    let canonical_workdir = std::fs::canonicalize(&workdir).expect("canonicalize workdir");
    assert_eq!(
        recorded_pwd.trim(),
        canonical_workdir.to_string_lossy(),
        "doctor must spawn plugins in workdir"
    );
}

#[test]
fn check_hooks_flags_empty_command_invalid_glob_and_missing_executable() {
    let dir = TempDir::new().expect("tempdir");
    let workdir = dir.path().join("repo");
    let scripts_dir = workdir.join("scripts");
    std::fs::create_dir_all(&scripts_dir).expect("create scripts dir");

    for hook in [
        dir.path().join("my-hook"),
        scripts_dir.join("local-hook.sh"),
    ] {
        std::fs::write(&hook, "").expect("create hook");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    let valid = check_hooks(
        &[
            HookConfig {
                event: HookEvent::PreToolUse,
                matchers: vec!["bash".into(), "github__*".into()],
                command: vec!["my-hook".into()],
                timeout_ms: None,
                on_error: HookErrorPolicy::Allow,
            },
            HookConfig {
                event: HookEvent::PostToolUse,
                matchers: Vec::new(),
                command: vec!["./scripts/local-hook.sh".into()],
                timeout_ms: None,
                on_error: HookErrorPolicy::Allow,
            },
        ],
        &[sample_guard_probe()],
        &workdir,
        Some(OsStr::new(dir.path())),
    );
    assert_eq!(valid.status, CheckStatus::Pass);
    assert!(valid.summary.contains("2 command hook(s), 2 plugin hook"));

    let missing_bin = check_hooks(
        &[HookConfig {
            event: HookEvent::PreToolUse,
            matchers: Vec::new(),
            command: vec!["nonexistent-hook-bin".into()],
            timeout_ms: None,
            on_error: HookErrorPolicy::Allow,
        }],
        &[],
        &workdir,
        Some(OsStr::new(dir.path())),
    );
    assert_eq!(missing_bin.status, CheckStatus::Warn);
    assert!(
        missing_bin
            .details
            .iter()
            .any(|d| d.contains("not found on PATH"))
    );

    let missing_rel = check_hooks(
        &[HookConfig {
            event: HookEvent::PreToolUse,
            matchers: Vec::new(),
            command: vec!["./scripts/missing.sh".into()],
            timeout_ms: None,
            on_error: HookErrorPolicy::Allow,
        }],
        &[],
        &workdir,
        Some(OsStr::new(dir.path())),
    );
    assert_eq!(missing_rel.status, CheckStatus::Warn);
    assert!(
        missing_rel
            .details
            .iter()
            .any(|d| d.contains("not found or not executable"))
    );

    let bad_glob = check_hooks(
        &[HookConfig {
            event: HookEvent::PreToolUse,
            matchers: vec!["[unclosed".into()],
            command: vec!["my-hook".into()],
            timeout_ms: None,
            on_error: HookErrorPolicy::Allow,
        }],
        &[],
        &workdir,
        Some(OsStr::new(dir.path())),
    );
    assert_eq!(bad_glob.status, CheckStatus::Fail);

    let empty_cmd = check_hooks(
        &[HookConfig {
            event: HookEvent::Stop,
            matchers: Vec::new(),
            command: Vec::new(),
            timeout_ms: None,
            on_error: HookErrorPolicy::Allow,
        }],
        &[],
        &workdir,
        None,
    );
    assert_eq!(empty_cmd.status, CheckStatus::Fail);
}

#[test]
fn check_hooks_deduplicates_subscriptions_and_reports_source_on_error_and_classifier() {
    let dir = TempDir::new().expect("tempdir");
    let hook_bin = dir.path().join("ok-hook");
    std::fs::write(&hook_bin, "").expect("write hook");
    std::fs::set_permissions(&hook_bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");

    let hooks = vec![
        HookConfig {
            event: HookEvent::PreToolUse,
            matchers: vec!["write".into(), "edit".into()],
            command: vec!["ok-hook".into()],
            timeout_ms: None,
            on_error: HookErrorPolicy::Block,
        },
        HookConfig {
            event: HookEvent::PreToolUse,
            matchers: vec!["edit".into(), "write".into()],
            command: vec!["ok-hook".into()],
            timeout_ms: None,
            on_error: HookErrorPolicy::Block,
        },
    ];
    let probes = vec![
        PluginProbeResult {
            config_name: "guard".to_owned(),
            manifest_name: Some("ox-plugin-guard".to_owned()),
            permission_classifier: true,
            hooks: vec![
                PluginHookSubscription {
                    event: HookEvent::PermissionRequest,
                    matchers: Vec::new(),
                    on_error: HookErrorPolicy::Allow,
                    stage: None,
                },
                PluginHookSubscription {
                    event: HookEvent::PermissionRequest,
                    matchers: vec!["*".into()],
                    on_error: HookErrorPolicy::Allow,
                    stage: None,
                },
            ],
            services: Vec::new(),
            status: PluginProbeStatus::Ready,
        },
        PluginProbeResult {
            config_name: "broken".to_owned(),
            manifest_name: None,
            permission_classifier: false,
            hooks: Vec::new(),
            services: Vec::new(),
            status: PluginProbeStatus::Failed("spawn failed".to_owned()),
        },
    ];

    let check = check_hooks(&hooks, &probes, dir.path(), Some(OsStr::new(dir.path())));
    assert_eq!(check.status, CheckStatus::Pass);
    assert_eq!(
        check.summary,
        "2 command hook(s), 2 plugin hook subscription(s)"
    );
    assert!(
        check
            .details
            .iter()
            .any(|d| d == "Auto permission classifier: active (plugin:ox-plugin-guard)"),
        "{:?}",
        check.details
    );
    assert!(
        check
            .details
            .iter()
            .any(|d| d == "PreToolUse [edit, write] — command hook (on_error: block) (x2)"),
        "{:?}",
        check.details
    );
    assert!(
        check
            .details
            .iter()
            .any(|d| d == "PermissionRequest [*] — plugin:ox-plugin-guard (on_error: allow) (x2)"),
        "{:?}",
        check.details
    );

    let no_classifier = check_hooks(&[], &[], dir.path(), None);
    assert!(
        no_classifier
            .details
            .iter()
            .any(|d| d == "Auto permission classifier: unavailable (no PermissionRequest command hook or permission_classifier plugin active)"),
        "{:?}",
        no_classifier.details
    );
}

#[test]
fn check_hooks_ignores_permission_request_plugin_without_classifier_capability() {
    let dir = TempDir::new().expect("tempdir");
    let non_classifier_perm_plugin = check_hooks(
        &[],
        &[PluginProbeResult {
            config_name: "audit".to_owned(),
            manifest_name: Some("audit-plugin".to_owned()),
            permission_classifier: false,
            hooks: vec![PluginHookSubscription {
                event: HookEvent::PermissionRequest,
                matchers: vec!["bash".into()],
                on_error: HookErrorPolicy::Allow,
                stage: None,
            }],
            services: Vec::new(),
            status: PluginProbeStatus::Ready,
        }],
        dir.path(),
        None,
    );
    assert!(
        non_classifier_perm_plugin
            .details
            .iter()
            .any(|d| d == "Auto permission classifier: unavailable (no PermissionRequest command hook or permission_classifier plugin active)"),
        "{:?}",
        non_classifier_perm_plugin.details
    );
}

#[test]
fn check_hooks_recognizes_command_permission_request_classifier() {
    let dir = TempDir::new().expect("tempdir");
    let cmd_perm_check = check_hooks(
        &[HookConfig {
            event: HookEvent::PermissionRequest,
            matchers: Vec::new(),
            command: vec!["/bin/sh".into()],
            timeout_ms: None,
            on_error: HookErrorPolicy::Allow,
        }],
        &[],
        dir.path(),
        None,
    );
    assert!(
        cmd_perm_check
            .details
            .iter()
            .any(|d| d == "Auto permission classifier: active (command hook)"),
        "{:?}",
        cmd_perm_check.details
    );
}

#[test]
fn resolve_stats_db_path_matches_plugin_precedence() {
    let stats_plugin = |config: serde_json::Value| PluginConfig {
        name: "stats".to_owned(),
        command: Vec::new(),
        enabled: None,
        timeout_ms: None,
        startup_timeout_ms: None,
        env: BTreeMap::new(),
        config,
    };

    let cli_path = PathBuf::from("/cli/stats.db");
    let config_path = PathBuf::from("/config/stats.db");
    let env_path = OsStr::new("/env/stats.db");
    let configured = [stats_plugin(json!({ "db_path": config_path }))];

    assert_eq!(
        resolve_stats_db_path(Some(cli_path.clone()), &configured, Some(env_path)),
        Some(cli_path)
    );
    assert_eq!(
        resolve_stats_db_path(None, &configured, Some(env_path)),
        Some(config_path.clone())
    );
    assert_eq!(
        resolve_stats_db_path(None, &[], Some(env_path)),
        Some(PathBuf::from("/env/stats.db"))
    );
    assert_eq!(
        resolve_stats_db_path(None, &[], Some(OsStr::new(""))),
        default_stats_db_path()
    );

    let preserved_across_null = [
        stats_plugin(json!({ "db_path": config_path })),
        stats_plugin(serde_json::Value::Null),
    ];
    assert_eq!(
        resolve_stats_db_path(None, &preserved_across_null, Some(env_path)),
        Some(config_path)
    );

    let cleared_by_empty_object = [
        stats_plugin(json!({ "db_path": "/first/stats.db" })),
        stats_plugin(json!({})),
    ];
    assert_eq!(
        resolve_stats_db_path(None, &cleared_by_empty_object, Some(env_path)),
        Some(PathBuf::from("/env/stats.db"))
    );

    let overridden_with_empty = [
        stats_plugin(json!({ "db_path": "/first/stats.db" })),
        stats_plugin(json!({ "db_path": "" })),
    ];
    assert_eq!(
        resolve_stats_db_path(None, &overridden_with_empty, Some(env_path)),
        Some(PathBuf::from("/env/stats.db"))
    );

    let plugin_env_override = [PluginConfig {
        env: BTreeMap::from([("OX_STATS_DB".to_owned(), "/plugin-env/stats.db".to_owned())]),
        ..stats_plugin(serde_json::Value::Null)
    }];
    assert_eq!(
        resolve_stats_db_path(None, &plugin_env_override, Some(env_path)),
        Some(PathBuf::from("/plugin-env/stats.db"))
    );

    let plugin_env_clears_host = [PluginConfig {
        env: BTreeMap::from([("OX_STATS_DB".to_owned(), String::new())]),
        ..stats_plugin(serde_json::Value::Null)
    }];
    assert_eq!(
        resolve_stats_db_path(None, &plugin_env_clears_host, Some(env_path)),
        default_stats_db_path()
    );

    let disabled = [PluginConfig {
        enabled: Some(false),
        env: BTreeMap::from([("OX_STATS_DB".to_owned(), "/plugin-env/stats.db".to_owned())]),
        ..stats_plugin(json!({ "db_path": "/disabled/stats.db" }))
    }];
    assert_eq!(
        resolve_stats_db_path(None, &disabled, Some(env_path)),
        Some(PathBuf::from("/env/stats.db"))
    );
}

#[test]
fn stats_doctor_schema_version_matches_plugin_schema_version() {
    assert_eq!(
        EXPECTED_STATS_SCHEMA_VERSION,
        ox_plugin_stats::CURRENT_SCHEMA_VERSION
    );
}

#[test]
fn storage_check_from_inspection_classifies_missing_ok_corrupt_and_future_schema() {
    let missing = SqliteInspection {
        path: PathBuf::from("/tmp/missing.db"),
        exists: false,
        size_bytes: 0,
        wal_size_bytes: 0,
        schema_version: None,
        max_supported_version: 1,
        integrity_ok: false,
        error: None,
    };
    assert_eq!(
        storage_check_from_inspection("storage:stats.db", &missing).status,
        CheckStatus::Pass
    );

    let ok = SqliteInspection {
        exists: true,
        size_bytes: 4096,
        wal_size_bytes: 512,
        schema_version: Some(1),
        integrity_ok: true,
        ..missing.clone()
    };
    let ok_check = storage_check_from_inspection("storage:stats.db", &ok);
    assert_eq!(ok_check.status, CheckStatus::Pass);
    assert!(ok_check.summary.contains("v1"));

    let future = SqliteInspection {
        schema_version: Some(99),
        ..ok.clone()
    };
    assert_eq!(
        storage_check_from_inspection("storage:stats.db", &future).status,
        CheckStatus::Fail
    );

    let corrupt = SqliteInspection {
        integrity_ok: false,
        error: Some("file is not a database".into()),
        ..ok
    };
    assert_eq!(
        storage_check_from_inspection("storage:stats.db", &corrupt).status,
        CheckStatus::Fail
    );
}

#[test]
fn storage_check_from_inspection_warns_only_when_wal_exceeds_threshold() {
    let large_main_db = SqliteInspection {
        path: PathBuf::from("/tmp/sessions.db"),
        exists: true,
        size_bytes: 512 * 1024 * 1024,
        wal_size_bytes: 1024,
        schema_version: Some(1),
        max_supported_version: 1,
        integrity_ok: true,
        error: None,
    };
    let pass_check = storage_check_from_inspection_with_wal_threshold(
        "storage:sessions.db",
        &large_main_db,
        SQLITE_WAL_WARN_BYTES,
        Some("run `ox sessions vacuum` to checkpoint and truncate the WAL sidecar"),
    );
    assert_eq!(pass_check.status, CheckStatus::Pass);
    assert!(pass_check.summary.contains("536870912 bytes"));

    let large_wal = SqliteInspection {
        wal_size_bytes: SQLITE_WAL_WARN_BYTES,
        ..large_main_db
    };
    let warn_check = storage_check_from_inspection_with_wal_threshold(
        "storage:sessions.db",
        &large_wal,
        SQLITE_WAL_WARN_BYTES,
        Some("run `ox sessions vacuum` to checkpoint and truncate the WAL sidecar"),
    );
    assert_eq!(warn_check.status, CheckStatus::Warn);
    assert!(warn_check.summary.contains("large WAL sidecar"));
    assert!(
        warn_check
            .details
            .iter()
            .any(|d| d.contains("ox sessions vacuum"))
    );
    assert!(!warn_check.details.iter().any(|d| d.contains("prune")));
}

#[test]
fn redact_proxy_url_masks_credentials_and_preserves_plain_urls() {
    assert_eq!(
        redact_proxy_url("http://user:s3cr3t@proxy.example.com:8080/path"),
        "http://[REDACTED]@proxy.example.com:8080/path"
    );
    assert_eq!(
        redact_proxy_url("https://user:p@ss@proxy.example.com:8443"),
        "https://[REDACTED]@proxy.example.com:8443"
    );
    assert_eq!(
        redact_proxy_url("http://proxy.example.com:8080"),
        "http://proxy.example.com:8080"
    );
    assert_eq!(
        redact_proxy_url("socks5://user@127.0.0.1:1080"),
        "socks5://[REDACTED]@127.0.0.1:1080"
    );
}

#[test]
fn check_sandbox_with_probe_reports_each_backend_and_disabled_state() {
    let dir = TempDir::new().expect("tempdir");
    let enabled_cfg = SandboxConfig::default();

    let seatbelt = check_sandbox_with_probe(
        &enabled_cfg,
        dir.path(),
        SandboxProbe {
            backend: SandboxBackend::Seatbelt,
            details: vec!["seatbelt: /usr/bin/sandbox-exec available".to_owned()],
        },
    );
    assert_eq!(seatbelt.name, "sandbox");
    assert_eq!(seatbelt.status, CheckStatus::Pass);
    assert!(seatbelt.summary.contains("Seatbelt"));

    let bwrap = check_sandbox_with_probe(
        &enabled_cfg,
        dir.path(),
        SandboxProbe {
            backend: SandboxBackend::LinuxBwrapLandlock,
            details: vec!["bwrap: available".to_owned()],
        },
    );
    assert_eq!(bwrap.status, CheckStatus::Pass);
    assert!(bwrap.summary.contains("bwrap"));

    let landlock_only = check_sandbox_with_probe(
        &enabled_cfg,
        dir.path(),
        SandboxProbe {
            backend: SandboxBackend::LinuxLandlockOnly,
            details: vec!["bwrap: unavailable".to_owned()],
        },
    );
    assert_eq!(landlock_only.status, CheckStatus::Warn);
    assert!(landlock_only.summary.contains("without bwrap"));

    let unavailable = check_sandbox_with_probe(
        &enabled_cfg,
        dir.path(),
        SandboxProbe {
            backend: SandboxBackend::Unavailable {
                reason: "kernel too old".to_owned(),
            },
            details: Vec::new(),
        },
    );
    assert_eq!(unavailable.status, CheckStatus::Warn);
    assert!(unavailable.summary.contains("kernel too old"));
    assert!(
        unavailable
            .details
            .iter()
            .any(|d| d == "linux_backend: auto")
    );

    let strict_bwrap_cfg = SandboxConfig {
        linux_backend: ox_core::config::LinuxSandboxBackend::Bwrap,
        ..SandboxConfig::default()
    };
    let strict_bwrap_unavailable = check_sandbox_with_probe(
        &strict_bwrap_cfg,
        dir.path(),
        SandboxProbe {
            backend: SandboxBackend::Unavailable {
                reason: "bwrap missing".to_owned(),
            },
            details: Vec::new(),
        },
    );
    assert_eq!(strict_bwrap_unavailable.status, CheckStatus::Fail);
    assert!(strict_bwrap_unavailable.summary.contains("bwrap missing"));
    assert!(
        strict_bwrap_unavailable
            .details
            .iter()
            .any(|d| d == "linux_backend: bwrap")
    );

    let disabled_cfg = SandboxConfig {
        enabled: false,
        ..SandboxConfig::default()
    };
    let disabled = check_sandbox_with_probe(
        &disabled_cfg,
        dir.path(),
        SandboxProbe {
            backend: SandboxBackend::Seatbelt,
            details: Vec::new(),
        },
    );
    assert_eq!(disabled.status, CheckStatus::Warn);
    assert!(disabled.summary.contains("disabled"));
}

const SAMPLE_CA_PEM: &str = indoc! {"
    -----BEGIN CERTIFICATE-----
    MIICETCCAbgCCQDJdUS14m8bWjAKBggqhkjOPQQDAjAXMRUwEwYDVQQDDAx0ZXN0
    LmludmFsaWQwHhcNMjYxMTMwMDk1MjAwWhcNMjYxMjAxMDk1MjAwWjAXMRUwEwYD
    VQQDDAx0ZXN0LmludmFsaWQwggFLMIIBAwYHKoZIzj0CATCB9wIBATAsBgcqhkjO
    PQEBAiEA/////wAAAAEAAAAAAAAAAAAAAAD///////////////8wWwQg/////wAA
    AAEAAAAAAAAAAAAAAAD///////////////wEIFrGNdiqOpPns+u9VXaYhrxlHQaw
    zFOw9jvOPD4n0mBLAxUAxJ02CIbnBJNqZnjhE50mt4GffpAEQQRrF9Hy4SxCR/i8
    5uVjpEDydwN9gS3rM6D0oTlF2JjClk/jQuL+Gn+bjufrSnwPnhYrzjNXazFezsu2
    QGg3v1H1AiEA/////wAAAAD//////////7zm+q2nF56E87nKwvxjJVECAQEDQgAE
    OvYM8OnZvwd3wGiHPbeXH1jGSl0BT/el4chhb37QqULW6cRcFXLu39F7Oi7nKatr
    po6nxG+RLOo2OTfMojPjvzAKBggqhkjOPQQDAgNHADBEAiAZv9lEi8cEU7HwyPKU
    dKd6+x5RFdCAUF0uIIyrVQxyxQIgKORyLumyytOzXJGaeF1A36OjB5pON7CIWxdm
    Gbktu40=
    -----END CERTIFICATE-----
"};

#[test]
fn check_tls_proxy_with_env_reports_ca_certs_key_files_and_proxy_redaction() {
    struct Case<'a> {
        label: &'a str,
        loaded: Option<LoadedConfig>,
        env_pairs: &'a [(&'a str, &'a str)],
        status: CheckStatus,
        present: &'a [&'a str],
        absent: &'a [&'a str],
    }

    let dir = TempDir::new().expect("tempdir");
    let ca_bundle = dir.path().join("ca.pem");
    std::fs::write(&ca_bundle, format!("{SAMPLE_CA_PEM}{SAMPLE_CA_PEM}")).expect("write ca bundle");
    let empty_key = dir.path().join("empty.key");
    std::fs::write(&empty_key, "   \n").expect("write empty key");
    let missing_key = dir.path().join("missing.key");

    let make_loaded = |toml_body: String| -> LoadedConfig {
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(&cfg_path, toml_body).expect("write config");
        Config::load_from_file(&cfg_path).expect("load config")
    };

    let ca_path_str = ca_bundle.display();
    let empty_key_str = empty_key.display();
    let missing_key_str = missing_key.display();

    let cases = [
        Case {
            label: "valid ca certs and proxy redaction vs no_proxy",
            loaded: Some(make_loaded(formatdoc! {r#"
                [providers.corp]
                wire = "openai"
                extra_ca_certs = ["{ca_path_str}"]
            "#})),
            env_pairs: &[
                (
                    "HTTPS_PROXY",
                    "http://alice:supersecret@proxy.example.com:8443",
                ),
                ("HTTP_PROXY", "http://bob:pw@http-proxy.example.com:8080"),
                ("ALL_PROXY", "socks5://carol:tok@socks.example.com:1080"),
                ("NO_PROXY", "localhost,127.0.0.1,.corp.example"),
            ],
            status: CheckStatus::Pass,
            present: &[
                "2 cert(s)",
                "env HTTPS_PROXY=http://[REDACTED]@proxy.example.com:8443",
                "env HTTP_PROXY=http://[REDACTED]@http-proxy.example.com:8080",
                "env ALL_PROXY=socks5://[REDACTED]@socks.example.com:1080",
                "env NO_PROXY=localhost,127.0.0.1,.corp.example",
            ],
            absent: &["supersecret", "bob:pw", "carol:tok"],
        },
        Case {
            label: "empty api_key_file warns",
            loaded: Some(make_loaded(formatdoc! {r#"
                [providers.corp]
                wire = "openai"
                api_key_file = "{empty_key_str}"
            "#})),
            env_pairs: &[],
            status: CheckStatus::Warn,
            present: &["is empty"],
            absent: &[],
        },
        Case {
            label: "unreadable api_key_file fails",
            loaded: Some(make_loaded(formatdoc! {r#"
                [providers.corp]
                wire = "openai"
                api_key_file = "{missing_key_str}"
            "#})),
            env_pairs: &[],
            status: CheckStatus::Fail,
            present: &["is unreadable"],
            absent: &[],
        },
    ];

    for case in cases {
        let check = check_tls_proxy_with_env(case.loaded.as_ref(), |var| {
            case.env_pairs
                .iter()
                .find_map(|(k, v)| (*k == var).then(|| (*v).to_owned()))
        });
        assert_eq!(check.status, case.status, "case `{}` status", case.label);
        let joined = check.details.join("\n");
        for needle in case.present {
            assert!(
                joined.contains(needle),
                "case `{}` missing `{needle}` in:\n{joined}",
                case.label
            );
        }
        for forbidden in case.absent {
            assert!(
                !joined.contains(forbidden),
                "case `{}` leaked `{forbidden}` in:\n{joined}",
                case.label
            );
        }
    }
}

#[tokio::test]
async fn check_daemon_with_reports_stopped_listening_env_and_invalid_config() {
    let dir = TempDir::new().expect("tempdir");
    let sock = dir.path().join("daemon.sock");

    let stopped = check_daemon_with(
        None,
        Some(sock.as_os_str()),
        Some(dir.path()),
        Some(dir.path()),
        |var| match var {
            "CI" => Some("true".to_owned()),
            "OX_NO_DAEMON" => Some("1".to_owned()),
            _ => None,
        },
    )
    .await;
    assert_eq!(stopped.name, "daemon");
    assert_eq!(stopped.status, CheckStatus::Pass);
    assert_eq!(stopped.summary, "daemon mode auto (stopped)");
    let joined = stopped.details.join("\n");
    assert!(joined.contains("mode: auto"), "{joined}");
    assert!(joined.contains("OX_NO_DAEMON is set"), "{joined}");
    assert!(joined.contains("CI detected"), "{joined}");
    assert!(joined.contains("stderr log:"), "{joined}");
    assert!(joined.contains("status: stopped"), "{joined}");

    let (_listener, _guard) = bind_private_unix_listener(&sock).expect("bind mock daemon socket");
    let running = check_daemon_with(
        None,
        Some(sock.as_os_str()),
        Some(dir.path()),
        Some(dir.path()),
        |_| None,
    )
    .await;
    assert_eq!(running.status, CheckStatus::Pass);
    assert_eq!(running.summary, "daemon mode auto (running)");

    // Drop the listener without removing the socket file to simulate a stale socket.
    let stale_sock = dir.path().join("stale.sock");
    {
        let _raw_listener =
            std::os::unix::net::UnixListener::bind(&stale_sock).expect("bind stale socket");
    }
    let stale = check_daemon_with(
        None,
        Some(stale_sock.as_os_str()),
        Some(dir.path()),
        Some(dir.path()),
        |_| None,
    )
    .await;
    assert_eq!(stale.status, CheckStatus::Pass);
    assert_eq!(stale.summary, "daemon mode auto (stopped)");
    assert!(
        stale
            .details
            .iter()
            .any(|line| line.contains("stale socket file present")),
        "{:?}",
        stale.details
    );

    let unresolved = check_daemon_with(None, None, None, None, |_| None).await;
    assert_eq!(unresolved.status, CheckStatus::Warn);
    assert!(unresolved.summary.contains("socket path unresolved"));

    let invalid_path = dir.path().join("invalid-daemon.toml");
    std::fs::write(
        &invalid_path,
        indoc! {r#"
            [daemon]
            enabled = "invalid"
        "#},
    )
    .expect("write invalid cfg");
    let invalid_loaded = Config::load_from_file(&invalid_path).expect("load raw table");
    let failed = check_daemon_with(
        Some(&invalid_loaded),
        Some(sock.as_os_str()),
        Some(dir.path()),
        Some(dir.path()),
        |_| None,
    )
    .await;
    assert_eq!(failed.status, CheckStatus::Fail);
    assert!(failed.summary.contains("invalid [daemon]"));
}

fn check_config(
    config_path: Option<PathBuf>,
    default_config_path: Option<PathBuf>,
) -> (DiagnosticCheck, Option<LoadedConfig>) {
    check_config_with_bundled(config_path, default_config_path, &[], |_| None)
}

fn plugin_config(name: &str, command: Vec<String>) -> PluginConfig {
    PluginConfig {
        name: name.to_owned(),
        command,
        enabled: None,
        timeout_ms: Some(5_000),
        startup_timeout_ms: Some(5_000),
        env: BTreeMap::new(),
        config: serde_json::Value::Null,
    }
}

fn barrier_plugin_command(
    mode: &str,
    fifo: &Path,
    shutdown_marker: &Path,
    plugin_name: &str,
) -> Vec<String> {
    let mut command = mock_plugin_command(mode, &[fifo, shutdown_marker]);
    command.push("--plugin-name".to_owned());
    command.push(plugin_name.to_owned());
    command
}

fn sample_guard_probe() -> PluginProbeResult {
    PluginProbeResult {
        config_name: "guard".to_owned(),
        manifest_name: Some("ox-plugin-guard".to_owned()),
        permission_classifier: true,
        hooks: vec![
            PluginHookSubscription {
                event: HookEvent::PreToolUse,
                matchers: vec!["bash".into()],
                on_error: HookErrorPolicy::Block,
                stage: None,
            },
            PluginHookSubscription {
                event: HookEvent::PermissionRequest,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
                stage: None,
            },
        ],
        services: Vec::new(),
        status: PluginProbeStatus::Ready,
    }
}

fn storage_check_from_inspection(name: &str, inspection: &SqliteInspection) -> DiagnosticCheck {
    storage_check_from_inspection_with_wal_threshold(name, inspection, SQLITE_WAL_WARN_BYTES, None)
}

#[test]
fn check_skills_from_plugins_projects_ready_degraded_failed_and_missing_states() {
    let ready = PluginProbeResult {
        config_name: "skills".to_owned(),
        manifest_name: Some("skills".to_owned()),
        permission_classifier: false,
        hooks: Vec::new(),
        services: vec![PluginServiceStatus {
            name: "skills".to_owned(),
            state: PluginServiceState::Ready,
            summary: Some("2 skill(s) discovered".to_owned()),
            error: None,
        }],
        status: PluginProbeStatus::Ready,
    };
    let degraded = PluginProbeResult {
        services: vec![PluginServiceStatus {
            name: "skills".to_owned(),
            state: PluginServiceState::Degraded,
            summary: Some("1 skill(s) discovered with 1 error(s)".to_owned()),
            error: Some("bad SKILL.md".to_owned()),
        }],
        ..ready.clone()
    };
    let failed = PluginProbeResult {
        services: Vec::new(),
        status: PluginProbeStatus::Failed("spawn failed".to_owned()),
        ..ready.clone()
    };

    let missing_check = super::workspace::check_skills_from_plugins(&[]);
    assert_eq!(missing_check.name, "skills");
    assert_eq!(missing_check.status, CheckStatus::Pass);

    let ready_check = super::workspace::check_skills_from_plugins(&[ready]);
    assert_eq!(ready_check.status, CheckStatus::Pass);
    assert_eq!(ready_check.summary, "2 skill(s) discovered");
    assert_eq!(ready_check.details, Vec::<String>::new());

    let degraded_check = super::workspace::check_skills_from_plugins(&[degraded]);
    assert_eq!(degraded_check.status, CheckStatus::Warn);
    assert_eq!(degraded_check.details, vec!["bad SKILL.md"]);

    let failed_check = super::workspace::check_skills_from_plugins(&[failed]);
    assert_eq!(failed_check.status, CheckStatus::Warn);
    assert_eq!(failed_check.details, vec!["spawn failed"]);
}

#[test]
fn extract_skill_inline_trigger_reads_tui_input_triggers_skill() {
    let parsed: toml::Table = toml::from_str(
        r#"
        [input.triggers]
        skill = ":"
        "#,
    )
    .expect("parse tui table");
    assert_eq!(
        crate::runtime::extract_skill_inline_trigger(&parsed),
        Some(":")
    );
    let legacy: toml::Table = toml::from_str(
        r#"
        [triggers]
        skill = ":"
        "#,
    )
    .expect("parse legacy table");
    assert_eq!(crate::runtime::extract_skill_inline_trigger(&legacy), None);
}
