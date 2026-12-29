use std::collections::BTreeMap;
use std::path::Path;

use indoc::indoc;
use ox_core::config::SandboxConfig;
use ox_core::plugin::PluginConfig;
use ox_core::trust::TrustDecision;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::super::{
    PluginDiscoveryContext, inject_tools_sandbox_config, is_daemon_global_plugin,
    merge_inline_plugin_tables, resolve_effective_plugins_with_ctx,
};
use super::plugin_entry;
use crate::test_support::write_executable;

#[test]
fn merge_inline_plugin_tables_auto_enables_respects_enabled_and_lets_plugins_override() {
    let workdir = TempDir::new().expect("workdir");
    let exe_dir = TempDir::new().expect("exe dir");
    let mcp_bin = write_executable(exe_dir.path(), "ox-plugin-mcp");
    let guard_bin = write_executable(exe_dir.path(), "ox-plugin-guard");
    let ctx = PluginDiscoveryContext {
        workdir: workdir.path(),
        trust: TrustDecision::Untrusted,
        exe_dir: Some(exe_dir.path()),
        path_env: None,
        xdg_config_home: None,
        referenced_auth_plugins: &[],
    };

    let mcp: toml::Table = toml::from_str(indoc! {r#"
        timeout_ms = 60000

        [servers.local]
        command = ["mcp-local"]
    "#})
    .expect("parse mcp table");
    let guard: toml::Table = toml::from_str(indoc! {"
        enabled = true

        [file_edits]
        enabled = true
    "})
    .expect("parse guard table");

    let merged = merge_inline_plugin_tables(&[], &mcp, &guard).expect("merge tables");
    let resolved = resolve_effective_plugins_with_ctx(&merged, &ctx);

    assert_eq!(resolved.len(), 2);
    assert_eq!(resolved[0].name, "guard");
    assert_eq!(
        resolved[0].command,
        vec![guard_bin.to_string_lossy().into_owned()]
    );
    assert_eq!(resolved[0].enabled, Some(true));
    assert_eq!(
        resolved[0].config,
        json!({ "file_edits": { "enabled": true } })
    );
    assert_eq!(resolved[1].name, "mcp");
    assert_eq!(
        resolved[1].command,
        vec![mcp_bin.to_string_lossy().into_owned()]
    );
    assert_eq!(resolved[1].enabled, None);
    assert_eq!(resolved[1].timeout_ms, Some(0));
    assert_eq!(
        resolved[1].config,
        json!({
            "timeout_ms": 60_000,
            "servers": { "local": { "command": ["mcp-local"] } }
        })
    );

    let disabled_guard: toml::Table = toml::from_str("enabled = false\n").expect("parse");
    let merged_disabled = merge_inline_plugin_tables(&[], &toml::Table::new(), &disabled_guard)
        .expect("merge disabled guard");
    assert_eq!(
        resolve_effective_plugins_with_ctx(&merged_disabled, &ctx),
        []
    );

    let explicit = vec![
        PluginConfig {
            enabled: Some(false),
            ..plugin_entry("guard")
        },
        PluginConfig {
            timeout_ms: Some(45_000),
            ..plugin_entry("mcp")
        },
    ];
    let overridden = merge_inline_plugin_tables(&explicit, &mcp, &guard).expect("merge override");
    let resolved_override = resolve_effective_plugins_with_ctx(&overridden, &ctx);

    assert_eq!(resolved_override.len(), 1);
    assert_eq!(resolved_override[0].name, "mcp");
    assert_eq!(resolved_override[0].timeout_ms, Some(45_000));
    assert_eq!(
        resolved_override[0].config,
        json!({
            "timeout_ms": 60_000,
            "servers": { "local": { "command": ["mcp-local"] } }
        })
    );

    let invalid: toml::Table = toml::from_str(r#"enabled = "yes""#).expect("parse");
    let err = merge_inline_plugin_tables(&[], &invalid, &toml::Table::new())
        .expect_err("non-boolean enabled must fail");
    assert!(err.to_string().contains("[mcp].enabled must be a boolean"));
}

#[test]
fn resolve_effective_plugins_prefers_sibling_exe_dir_over_path_and_skips_missing() {
    let workdir = TempDir::new().expect("workdir");
    let exe_dir = TempDir::new().expect("exe dir");
    let path_dir = TempDir::new().expect("path dir");

    let sibling_compaction = write_executable(exe_dir.path(), "ox-plugin-compaction");
    _ = write_executable(path_dir.path(), "ox-plugin-compaction");
    let path_stats = write_executable(path_dir.path(), "ox-plugin-stats");
    _ = write_executable(exe_dir.path(), "ox-plugin-evil");
    _ = write_executable(path_dir.path(), "ox-plugin-evil");

    let ctx = PluginDiscoveryContext {
        workdir: workdir.path(),
        trust: TrustDecision::Untrusted,
        exe_dir: Some(exe_dir.path()),
        path_env: Some(path_dir.path().as_os_str()),
        xdg_config_home: None,
        referenced_auth_plugins: &[],
    };

    let resolved = resolve_effective_plugins_with_ctx(&[], &ctx);
    assert_eq!(resolved.len(), 2);
    assert_eq!(resolved[0].name, "compaction");
    assert_eq!(
        resolved[0].command,
        vec![sibling_compaction.to_string_lossy().into_owned()]
    );
    assert_eq!(resolved[0].timeout_ms, Some(0));
    assert_eq!(resolved[1].name, "stats");
    assert_eq!(
        resolved[1].command,
        vec![path_stats.to_string_lossy().into_owned()]
    );

    let empty_ctx = PluginDiscoveryContext {
        workdir: workdir.path(),
        trust: TrustDecision::Untrusted,
        exe_dir: None,
        path_env: None,
        xdg_config_home: None,
        referenced_auth_plugins: &[],
    };
    assert_eq!(resolve_effective_plugins_with_ctx(&[], &empty_ctx), []);

    let relative_path_env =
        std::env::join_paths([Path::new(""), Path::new("."), Path::new("./bin")])
            .expect("join relative PATH entries");
    let relative_ctx = PluginDiscoveryContext {
        workdir: workdir.path(),
        trust: TrustDecision::Untrusted,
        exe_dir: None,
        path_env: Some(relative_path_env.as_os_str()),
        xdg_config_home: None,
        referenced_auth_plugins: &[],
    };
    assert_eq!(resolve_effective_plugins_with_ctx(&[], &relative_ctx), []);

    let mixed_path_env = std::env::join_paths([Path::new(""), Path::new("."), path_dir.path()])
        .expect("join mixed PATH entries");
    assert_eq!(
        ox_core::plugin::resolve_plugin_binary_in(
            "ox-plugin-stats",
            None,
            Some(mixed_path_env.as_os_str()),
        ),
        Some(path_stats)
    );
}

#[test]
fn resolve_effective_plugins_supports_opt_out_config_only_and_explicit_command() {
    let workdir = TempDir::new().expect("workdir");
    let exe_dir = TempDir::new().expect("exe dir");
    let compaction_bin = write_executable(exe_dir.path(), "ox-plugin-compaction");
    _ = write_executable(exe_dir.path(), "ox-plugin-stats");

    let ctx = PluginDiscoveryContext {
        workdir: workdir.path(),
        trust: TrustDecision::Untrusted,
        exe_dir: Some(exe_dir.path()),
        path_env: None,
        xdg_config_home: None,
        referenced_auth_plugins: &[],
    };

    let configured = vec![
        PluginConfig {
            enabled: Some(false),
            ..plugin_entry("stats")
        },
        PluginConfig {
            timeout_ms: Some(45_000),
            env: BTreeMap::from([("A".to_owned(), "1".to_owned())]),
            config: json!({ "max_tokens": 2048 }),
            ..plugin_entry("compaction")
        },
        PluginConfig {
            env: BTreeMap::from([("B".to_owned(), "2".to_owned())]),
            ..plugin_entry("compaction")
        },
        PluginConfig {
            command: vec!["/custom/mcp".to_owned()],
            ..plugin_entry("mcp")
        },
        PluginConfig {
            enabled: Some(false),
            command: vec!["/custom/disabled".to_owned()],
            ..plugin_entry("disabled-custom")
        },
        PluginConfig {
            command: Vec::new(),
            ..plugin_entry("broken-custom")
        },
    ];

    let resolved = resolve_effective_plugins_with_ctx(&configured, &ctx);
    let names: Vec<&str> = resolved.iter().map(|cfg| cfg.name.as_str()).collect();
    assert_eq!(names, vec!["compaction", "mcp", "broken-custom"]);

    assert_eq!(
        resolved[0].command,
        vec![compaction_bin.to_string_lossy().into_owned()]
    );
    assert_eq!(resolved[0].timeout_ms, Some(45_000));
    assert_eq!(resolved[0].env.get("A").map(String::as_str), Some("1"));
    assert_eq!(resolved[0].env.get("B").map(String::as_str), Some("2"));
    assert_eq!(resolved[0].config, json!({ "max_tokens": 2048 }));

    assert_eq!(resolved[1].command, vec!["/custom/mcp"]);
    assert_eq!(resolved[2].command, Vec::<String>::new());
}

#[test]
fn resolve_effective_plugins_gates_mcp_on_trust_config_files_inline_config_and_enabled() {
    let workdir = TempDir::new().expect("workdir");
    let exe_dir = TempDir::new().expect("exe dir");
    let xdg_dir = TempDir::new().expect("xdg dir");
    let mcp_bin = write_executable(exe_dir.path(), "ox-plugin-mcp");
    let mcp_bin_str = mcp_bin.to_string_lossy().into_owned();

    let base_ctx = PluginDiscoveryContext {
        workdir: workdir.path(),
        trust: TrustDecision::Untrusted,
        exe_dir: Some(exe_dir.path()),
        path_env: None,
        xdg_config_home: Some(xdg_dir.path()),
        referenced_auth_plugins: &[],
    };

    assert_eq!(resolve_effective_plugins_with_ctx(&[], &base_ctx), []);

    let project_ox = workdir.path().join(".ox");
    std::fs::create_dir_all(&project_ox).expect("create .ox");
    let project_mcp = project_ox.join("mcp.toml");
    std::fs::write(&project_mcp, "[servers]\n").expect("write project mcp.toml");

    assert_eq!(resolve_effective_plugins_with_ctx(&[], &base_ctx), []);

    let trusted_ctx = PluginDiscoveryContext {
        trust: TrustDecision::Allowed,
        ..base_ctx
    };
    let trusted_resolved = resolve_effective_plugins_with_ctx(&[], &trusted_ctx);
    assert_eq!(trusted_resolved.len(), 1);
    assert_eq!(trusted_resolved[0].name, "mcp");
    assert_eq!(
        trusted_resolved[0].command,
        vec![
            mcp_bin_str.clone(),
            "--config".to_owned(),
            project_mcp.to_string_lossy().into_owned(),
        ]
    );

    let user_ox = xdg_dir.path().join("ox");
    std::fs::create_dir_all(&user_ox).expect("create user ox dir");
    let user_mcp_json = user_ox.join("mcp.json");
    std::fs::write(&user_mcp_json, "{}").expect("write user mcp.json");

    let xdg_resolved = resolve_effective_plugins_with_ctx(&[], &base_ctx);
    assert_eq!(xdg_resolved.len(), 1);
    assert_eq!(
        xdg_resolved[0].command,
        vec![
            mcp_bin_str.clone(),
            "--config".to_owned(),
            user_mcp_json.to_string_lossy().into_owned(),
        ]
    );

    let trusted_precedence = resolve_effective_plugins_with_ctx(&[], &trusted_ctx);
    assert_eq!(trusted_precedence.len(), 1);
    assert_eq!(
        trusted_precedence[0].command,
        vec![
            mcp_bin_str.clone(),
            "--config".to_owned(),
            project_mcp.to_string_lossy().into_owned(),
        ]
    );

    let disabled = vec![PluginConfig {
        enabled: Some(false),
        ..plugin_entry("mcp")
    }];
    assert_eq!(
        resolve_effective_plugins_with_ctx(&disabled, &trusted_ctx),
        []
    );

    let no_files_ctx = PluginDiscoveryContext {
        xdg_config_home: None,
        ..base_ctx
    };
    let inline_cfg = vec![PluginConfig {
        config: json!({ "servers": { "local": { "command": "echo" } } }),
        ..plugin_entry("mcp")
    }];
    let inline_resolved = resolve_effective_plugins_with_ctx(&inline_cfg, &no_files_ctx);
    assert_eq!(inline_resolved.len(), 1);
    assert_eq!(inline_resolved[0].command, vec![mcp_bin_str.clone()]);

    let force_enabled = vec![PluginConfig {
        enabled: Some(true),
        ..plugin_entry("mcp")
    }];
    let forced_resolved = resolve_effective_plugins_with_ctx(&force_enabled, &no_files_ctx);
    assert_eq!(forced_resolved.len(), 1);
    assert_eq!(forced_resolved[0].command, vec![mcp_bin_str]);
}

#[test]
fn resolve_effective_plugins_auto_enables_tools_with_unbounded_default_timeout() {
    let workdir = TempDir::new().expect("workdir");
    let exe_dir = TempDir::new().expect("exe dir");
    let tools_bin = write_executable(exe_dir.path(), "ox-plugin-tools");
    let tools_bin_str = tools_bin.to_string_lossy().into_owned();

    let ctx = PluginDiscoveryContext {
        workdir: workdir.path(),
        trust: TrustDecision::Untrusted,
        exe_dir: Some(exe_dir.path()),
        path_env: None,
        xdg_config_home: None,
        referenced_auth_plugins: &[],
    };

    let auto = resolve_effective_plugins_with_ctx(&[], &ctx);
    assert_eq!(auto.len(), 1);
    assert_eq!(auto[0].name, "tools");
    assert_eq!(auto[0].command, vec![tools_bin_str.clone()]);
    assert_eq!(auto[0].timeout_ms, Some(0));

    let env_only = vec![PluginConfig {
        env: BTreeMap::from([("FOO".to_owned(), "bar".to_owned())]),
        ..plugin_entry("tools")
    }];
    let with_env = resolve_effective_plugins_with_ctx(&env_only, &ctx);
    assert_eq!(with_env.len(), 1);
    assert_eq!(with_env[0].timeout_ms, Some(0));
    assert_eq!(with_env[0].env.get("FOO").map(String::as_str), Some("bar"));

    let custom_timeout = vec![PluginConfig {
        timeout_ms: Some(15_000),
        ..plugin_entry("tools")
    }];
    let overridden = resolve_effective_plugins_with_ctx(&custom_timeout, &ctx);
    assert_eq!(overridden.len(), 1);
    assert_eq!(overridden[0].command, vec![tools_bin_str]);
    assert_eq!(overridden[0].timeout_ms, Some(15_000));

    let disabled = vec![PluginConfig {
        enabled: Some(false),
        ..plugin_entry("tools")
    }];
    assert_eq!(resolve_effective_plugins_with_ctx(&disabled, &ctx), []);
}

#[test]
fn resolve_effective_plugins_gates_layered_plugins_on_trust_files_inline_config_and_enabled() {
    assert_layered_plugin_gating(
        "guard",
        "ox-plugin-guard",
        "guard.toml",
        "rules = []\n",
        &json!({ "rules": [{ "event": "Stop", "prompt": "Check." }] }),
    );
}

#[test]
fn resolve_effective_plugins_auto_enables_goal_and_layers_trusted_configs() {
    let workdir = TempDir::new().expect("workdir");
    let exe_dir = TempDir::new().expect("exe dir");
    let xdg_dir = TempDir::new().expect("xdg dir");
    let bin = write_executable(exe_dir.path(), "ox-plugin-goal");
    let bin_str = bin.to_string_lossy().into_owned();

    let base_ctx = PluginDiscoveryContext {
        workdir: workdir.path(),
        trust: TrustDecision::Untrusted,
        exe_dir: Some(exe_dir.path()),
        path_env: None,
        xdg_config_home: Some(xdg_dir.path()),
        referenced_auth_plugins: &[],
    };
    let auto = resolve_effective_plugins_with_ctx(&[], &base_ctx);
    assert_eq!(auto.len(), 1);
    assert_eq!(auto[0].name, "goal");
    assert_eq!(auto[0].command, vec![bin_str.clone()]);
    assert_eq!(auto[0].timeout_ms, Some(0));

    let project_ox = workdir.path().join(".ox");
    std::fs::create_dir_all(&project_ox).expect("create .ox");
    let project_cfg = project_ox.join("goal.toml");
    std::fs::write(&project_cfg, "max_rounds = 10\n").expect("write project config");
    let untrusted = resolve_effective_plugins_with_ctx(&[], &base_ctx);
    assert_eq!(untrusted.len(), 1);
    assert_eq!(untrusted[0].command, vec![bin_str.clone()]);

    let trusted_ctx = PluginDiscoveryContext {
        trust: TrustDecision::Allowed,
        ..base_ctx
    };
    let trusted_resolved = resolve_effective_plugins_with_ctx(&[], &trusted_ctx);
    assert_eq!(trusted_resolved.len(), 1);
    assert_eq!(
        trusted_resolved[0].command,
        vec![
            bin_str.clone(),
            "--overlay".to_owned(),
            project_cfg.to_string_lossy().into_owned(),
        ]
    );

    let user_ox = xdg_dir.path().join("ox");
    std::fs::create_dir_all(&user_ox).expect("create user ox dir");
    let user_cfg = user_ox.join("goal.toml");
    std::fs::write(&user_cfg, "max_rounds = 20\n").expect("write user config");
    let layered = resolve_effective_plugins_with_ctx(&[], &trusted_ctx);
    assert_eq!(layered.len(), 1);
    assert_eq!(
        layered[0].command,
        vec![
            bin_str,
            "--config".to_owned(),
            user_cfg.to_string_lossy().into_owned(),
            "--overlay".to_owned(),
            project_cfg.to_string_lossy().into_owned(),
        ]
    );

    let disabled = vec![PluginConfig {
        enabled: Some(false),
        ..plugin_entry("goal")
    }];
    assert_eq!(
        resolve_effective_plugins_with_ctx(&disabled, &trusted_ctx),
        []
    );
}

fn assert_layered_plugin_gating(
    name: &str,
    binary: &str,
    filename: &str,
    file_body: &str,
    inline_config: &Value,
) {
    let workdir = TempDir::new().expect("workdir");
    let exe_dir = TempDir::new().expect("exe dir");
    let xdg_dir = TempDir::new().expect("xdg dir");
    let bin = write_executable(exe_dir.path(), binary);
    let bin_str = bin.to_string_lossy().into_owned();

    let base_ctx = PluginDiscoveryContext {
        workdir: workdir.path(),
        trust: TrustDecision::Untrusted,
        exe_dir: Some(exe_dir.path()),
        path_env: None,
        xdg_config_home: Some(xdg_dir.path()),
        referenced_auth_plugins: &[],
    };
    assert_eq!(resolve_effective_plugins_with_ctx(&[], &base_ctx), []);

    let project_ox = workdir.path().join(".ox");
    std::fs::create_dir_all(&project_ox).expect("create .ox");
    let project_cfg = project_ox.join(filename);
    std::fs::write(&project_cfg, file_body).expect("write project config");
    assert_eq!(resolve_effective_plugins_with_ctx(&[], &base_ctx), []);

    let trusted_ctx = PluginDiscoveryContext {
        trust: TrustDecision::Allowed,
        ..base_ctx
    };
    let trusted_resolved = resolve_effective_plugins_with_ctx(&[], &trusted_ctx);
    assert_eq!(trusted_resolved.len(), 1);
    assert_eq!(trusted_resolved[0].name, name);
    assert_eq!(trusted_resolved[0].timeout_ms, Some(0));
    assert_eq!(
        trusted_resolved[0].command,
        vec![
            bin_str.clone(),
            "--overlay".to_owned(),
            project_cfg.to_string_lossy().into_owned(),
        ]
    );

    let user_ox = xdg_dir.path().join("ox");
    std::fs::create_dir_all(&user_ox).expect("create user ox dir");
    let user_cfg = user_ox.join(filename);
    std::fs::write(&user_cfg, file_body).expect("write user config");

    let xdg_resolved = resolve_effective_plugins_with_ctx(&[], &base_ctx);
    assert_eq!(xdg_resolved.len(), 1);
    assert_eq!(
        xdg_resolved[0].command,
        vec![
            bin_str.clone(),
            "--config".to_owned(),
            user_cfg.to_string_lossy().into_owned(),
        ]
    );

    let layered_resolved = resolve_effective_plugins_with_ctx(&[], &trusted_ctx);
    assert_eq!(layered_resolved.len(), 1);
    assert_eq!(
        layered_resolved[0].command,
        vec![
            bin_str.clone(),
            "--config".to_owned(),
            user_cfg.to_string_lossy().into_owned(),
            "--overlay".to_owned(),
            project_cfg.to_string_lossy().into_owned(),
        ]
    );

    let disabled = vec![PluginConfig {
        enabled: Some(false),
        ..plugin_entry(name)
    }];
    assert_eq!(
        resolve_effective_plugins_with_ctx(&disabled, &trusted_ctx),
        []
    );

    let no_files_ctx = PluginDiscoveryContext {
        xdg_config_home: None,
        ..base_ctx
    };
    for entry in [
        PluginConfig {
            config: inline_config.clone(),
            ..plugin_entry(name)
        },
        PluginConfig {
            enabled: Some(true),
            ..plugin_entry(name)
        },
    ] {
        let resolved = resolve_effective_plugins_with_ctx(&[entry], &no_files_ctx);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].command, vec![bin_str.clone()]);
        assert_eq!(resolved[0].timeout_ms, Some(0));
    }
}

#[test]
fn resolve_effective_plugins_applies_and_folds_startup_timeout_defaults() {
    fn by_name<'a>(entries: &'a [PluginConfig], name: &str) -> &'a PluginConfig {
        entries
            .iter()
            .find(|entry| entry.name == name)
            .unwrap_or_else(|| panic!("missing plugin `{name}`"))
    }

    let workdir = TempDir::new().expect("workdir");
    let exe_dir = TempDir::new().expect("exe dir");
    _ = write_executable(exe_dir.path(), "ox-plugin-compaction");
    _ = write_executable(exe_dir.path(), "ox-plugin-tools");
    _ = write_executable(exe_dir.path(), "ox-plugin-guard");
    _ = write_executable(exe_dir.path(), "ox-plugin-mcp");

    let project_ox = workdir.path().join(".ox");
    std::fs::create_dir_all(&project_ox).expect("create .ox");
    std::fs::write(project_ox.join("guard.toml"), "rules = []\n").expect("write guard.toml");
    std::fs::write(project_ox.join("mcp.toml"), "[servers]\n").expect("write mcp.toml");

    let ctx = PluginDiscoveryContext {
        workdir: workdir.path(),
        trust: TrustDecision::Allowed,
        exe_dir: Some(exe_dir.path()),
        path_env: None,
        xdg_config_home: None,
        referenced_auth_plugins: &[],
    };

    let defaults = resolve_effective_plugins_with_ctx(&[], &ctx);
    assert_eq!(by_name(&defaults, "mcp").timeout_ms, Some(0));
    assert_eq!(by_name(&defaults, "mcp").startup_timeout_ms, Some(0));
    for other in ["compaction", "tools", "guard"] {
        assert_eq!(by_name(&defaults, other).timeout_ms, Some(0), "{other}");
        assert_eq!(
            by_name(&defaults, other).startup_timeout_ms,
            None,
            "{other}"
        );
    }

    // Explicit [[plugins]].timeout_ms on mcp leaves startup_timeout_ms unset so it inherits.
    let explicit_timeout = vec![PluginConfig {
        timeout_ms: Some(45_000),
        ..plugin_entry("mcp")
    }];
    let resolved = resolve_effective_plugins_with_ctx(&explicit_timeout, &ctx);
    assert_eq!(by_name(&resolved, "mcp").timeout_ms, Some(45_000));
    assert_eq!(by_name(&resolved, "mcp").startup_timeout_ms, None);

    // Explicit [[plugins]].timeout_ms = 0 on mcp preserves startup_timeout_ms = Some(0).
    let explicit_unbounded_timeout = vec![PluginConfig {
        timeout_ms: Some(0),
        ..plugin_entry("mcp")
    }];
    let resolved = resolve_effective_plugins_with_ctx(&explicit_unbounded_timeout, &ctx);
    assert_eq!(by_name(&resolved, "mcp").timeout_ms, Some(0));
    assert_eq!(by_name(&resolved, "mcp").startup_timeout_ms, Some(0));

    // Explicit [[plugins]].startup_timeout_ms is preserved alongside default timeout_ms = 0.
    let explicit_startup = vec![PluginConfig {
        startup_timeout_ms: Some(90_000),
        ..plugin_entry("mcp")
    }];
    let resolved = resolve_effective_plugins_with_ctx(&explicit_startup, &ctx);
    assert_eq!(by_name(&resolved, "mcp").timeout_ms, Some(0));
    assert_eq!(by_name(&resolved, "mcp").startup_timeout_ms, Some(90_000));

    // Duplicate entries fold startup_timeout_ms with later non-None values winning.
    let folded_entries = vec![
        PluginConfig {
            startup_timeout_ms: Some(60_000),
            ..plugin_entry("mcp")
        },
        PluginConfig {
            env: BTreeMap::from([("A".to_owned(), "1".to_owned())]),
            ..plugin_entry("mcp")
        },
        PluginConfig {
            startup_timeout_ms: Some(120_000),
            ..plugin_entry("mcp")
        },
    ];
    let resolved = resolve_effective_plugins_with_ctx(&folded_entries, &ctx);
    assert_eq!(by_name(&resolved, "mcp").startup_timeout_ms, Some(120_000));
    assert_eq!(
        by_name(&resolved, "mcp").env.get("A").map(String::as_str),
        Some("1")
    );
}

#[test]
fn resolve_effective_plugins_gates_auth_openai_on_provider_reference_and_explicit_config() {
    let workdir = TempDir::new().expect("workdir");
    let exe_dir = TempDir::new().expect("exe dir");
    let auth_bin = write_executable(exe_dir.path(), "ox-plugin-auth-openai");

    let unreferenced_ctx = PluginDiscoveryContext {
        workdir: workdir.path(),
        trust: TrustDecision::Untrusted,
        exe_dir: Some(exe_dir.path()),
        path_env: None,
        xdg_config_home: None,
        referenced_auth_plugins: &[],
    };
    assert_eq!(
        resolve_effective_plugins_with_ctx(&[], &unreferenced_ctx),
        []
    );

    let refs = vec!["auth-openai".to_owned()];
    let referenced_ctx = PluginDiscoveryContext {
        referenced_auth_plugins: &refs,
        ..unreferenced_ctx
    };
    let auto_enabled = resolve_effective_plugins_with_ctx(&[], &referenced_ctx);
    assert_eq!(auto_enabled.len(), 1);
    assert_eq!(auto_enabled[0].name, "auth-openai");
    assert_eq!(
        auto_enabled[0].command,
        vec![auth_bin.to_string_lossy().into_owned()]
    );

    let disabled = vec![PluginConfig {
        enabled: Some(false),
        ..plugin_entry("auth-openai")
    }];
    assert_eq!(
        resolve_effective_plugins_with_ctx(&disabled, &referenced_ctx),
        []
    );

    let explicit = vec![plugin_entry("auth-openai")];
    let explicitly_enabled = resolve_effective_plugins_with_ctx(&explicit, &unreferenced_ctx);
    assert_eq!(explicitly_enabled.len(), 1);
    assert_eq!(explicitly_enabled[0].name, "auth-openai");

    assert!(is_daemon_global_plugin("auth-openai"));
    assert!(is_daemon_global_plugin("auth-custom"));
}

#[test]
fn inject_tools_sandbox_config_populates_tools_plugin_and_preserves_existing_keys() {
    let dir = TempDir::new().expect("tempdir");
    let ox_bin = Path::new("/usr/local/bin/ox");
    let enabled_cfg = SandboxConfig::default();
    let expected_spec =
        serde_json::to_value(enabled_cfg.resolve(dir.path())).expect("serialize expected spec");

    let mut plugins = vec![
        PluginConfig {
            config: json!({ "existing_key": "keep" }),
            ..plugin_entry("tools")
        },
        plugin_entry("memory"),
    ];
    inject_tools_sandbox_config(&mut plugins, &enabled_cfg, dir.path(), Some(ox_bin))
        .expect("inject with existing config");

    let tools_cfg = plugins[0].config.as_object().expect("tools config object");
    assert_eq!(tools_cfg.get("existing_key"), Some(&json!("keep")));
    assert_eq!(tools_cfg.get("ox_bin"), Some(&json!("/usr/local/bin/ox")));
    assert_eq!(tools_cfg.get("sandbox"), Some(&expected_spec));
    assert_eq!(plugins[1].config, Value::Null);

    let mut null_plugins = vec![plugin_entry("tools")];
    inject_tools_sandbox_config(&mut null_plugins, &enabled_cfg, dir.path(), None)
        .expect("inject into null config");
    let promoted_cfg = null_plugins[0]
        .config
        .as_object()
        .expect("promoted tools config object");
    assert_eq!(promoted_cfg.get("sandbox"), Some(&expected_spec));
    assert!(!promoted_cfg.contains_key("ox_bin"));

    let mut disabled_plugins = vec![plugin_entry("tools")];
    let disabled_cfg = SandboxConfig {
        enabled: false,
        ..SandboxConfig::default()
    };
    inject_tools_sandbox_config(
        &mut disabled_plugins,
        &disabled_cfg,
        dir.path(),
        Some(ox_bin),
    )
    .expect("skip when disabled");
    assert_eq!(disabled_plugins[0].config, Value::Null);
}
