use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use indoc::{formatdoc, indoc};

use super::super::ProviderWire;
use super::*;

#[test]
fn load_layered_config_with_drop_ins_and_per_kind_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    fs::write(
        root.join("config.toml"),
        indoc! {r#"
            default_model = "base-model"
            theme = "default"
        "#},
    )
    .unwrap();

    fs::create_dir_all(root.join("config.d")).unwrap();
    fs::write(
        root.join("config.d/10-override.toml"),
        indoc! {r#"
            default_model = "fast"
            theme = "solarized"
        "#},
    )
    .unwrap();
    fs::write(
        root.join("config.d/.hidden.toml"),
        r#"default_model = "bad""#,
    )
    .unwrap();
    fs::write(root.join("config.d/README.md"), "not toml").unwrap();

    fs::create_dir_all(root.join("providers")).unwrap();
    fs::write(
        root.join("providers/corp.toml"),
        indoc! {r#"
            wire = "openai"
            base_url = "https://corp.invalid/v1"
            timeout_ms = 20000
        "#},
    )
    .unwrap();

    fs::create_dir_all(root.join("models")).unwrap();
    fs::write(
        root.join("models/fast.toml"),
        indoc! {r#"
            provider = "corp"
            model = "corp-fast-1"
            max_output_tokens = 2048
        "#},
    )
    .unwrap();

    fs::create_dir_all(root.join("profiles")).unwrap();
    fs::write(root.join("profiles/daily.toml"), r#"model = "fast""#).unwrap();

    fs::create_dir_all(root.join("hooks")).unwrap();
    fs::write(
        root.join("hooks/01-gate.toml"),
        indoc! {r#"
            event = "PreToolUse"
            matchers = ["bash"]
            command = ["/bin/true"]
        "#},
    )
    .unwrap();

    fs::create_dir_all(root.join("plugins")).unwrap();
    fs::write(
        root.join("plugins/01-mcp.toml"),
        indoc! {r#"
            name = "mcp"
            command = ["ox-plugin-mcp"]
        "#},
    )
    .unwrap();

    fs::create_dir_all(root.join("themes")).unwrap();
    fs::write(root.join("themes/solarized.toml"), "# theme").unwrap();

    let loaded = Config::load_from_file(&root.join("config.toml"), &[]).unwrap();
    assert_eq!(loaded.config.default_model.as_deref(), Some("fast"));
    assert_eq!(loaded.config.theme.as_deref(), Some("solarized"));
    assert_eq!(loaded.config.providers["corp"].wire, ProviderWire::OpenAi);
    assert_eq!(loaded.config.models["fast"].model, "corp-fast-1");
    assert_eq!(
        loaded
            .config
            .profile("daily")
            .and_then(|p| p.model.as_deref()),
        Some("fast")
    );
    assert_eq!(loaded.config.hooks.len(), 1);
    assert_eq!(loaded.config.plugins.len(), 1);
    assert_eq!(
        loaded.resolve_theme("solarized"),
        Some(root.join("themes/solarized.toml").as_path())
    );
    assert_eq!(loaded.resolve_theme("missing"), None);
    assert!(loaded.sources.len() >= 7);
}

#[test]
fn load_from_dir_works_without_config_toml() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    fs::create_dir_all(root.join("providers")).unwrap();
    fs::write(root.join("providers/google.toml"), r#"wire = "google""#).unwrap();

    let loaded = Config::load_from_dir(root, &[]).unwrap();
    assert_eq!(loaded.config.providers["google"].wire, ProviderWire::Google);
    assert_eq!(loaded.sources, vec![root.join("providers/google.toml")]);
}

#[test]
fn load_drop_ins_respect_lexicographical_order_and_skip_non_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    fs::create_dir_all(root.join("config.d/subdir.toml")).unwrap();
    fs::write(
        root.join("config.d/02-second.toml"),
        r#"default_model = "second""#,
    )
    .unwrap();
    fs::write(
        root.join("config.d/01-first.toml"),
        r#"default_model = "first""#,
    )
    .unwrap();

    fs::create_dir_all(root.join("hooks")).unwrap();
    fs::write(
        root.join("hooks/02-second.toml"),
        indoc! {r#"
            event = "PostToolUse"
            command = ["/bin/true"]
        "#},
    )
    .unwrap();
    fs::write(
        root.join("hooks/01-first.toml"),
        indoc! {r#"
            event = "PreToolUse"
            command = ["/bin/true"]
        "#},
    )
    .unwrap();

    let loaded = Config::load_from_dir(root, &[]).unwrap();
    assert_eq!(loaded.config.default_model.as_deref(), Some("second"));
    assert_eq!(
        loaded.sources,
        vec![
            root.join("config.d/01-first.toml"),
            root.join("config.d/02-second.toml"),
            root.join("hooks/01-first.toml"),
            root.join("hooks/02-second.toml"),
        ]
    );
    assert_eq!(loaded.config.hooks.len(), 2);
}

#[test]
fn load_drop_ins_reports_broken_symlink_and_non_dir_errors() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("config.d")).unwrap();

    let broken = root.join("config.d/03-broken.toml");
    std::os::unix::fs::symlink(root.join("does-not-exist.toml"), &broken).unwrap();
    let err = Config::load_from_dir(root, &[]).unwrap_err();
    assert!(matches!(err, ConfigError::ReadFile { .. }));
    assert!(err.to_string().contains("03-broken.toml"));
    fs::remove_file(&broken).unwrap();

    fs::write(root.join("providers"), "not a dir").unwrap();
    let err = Config::load_from_dir(root, &[]).unwrap_err();
    assert!(matches!(err, ConfigError::ReadDir { .. }));
    assert!(err.to_string().contains("providers"));
}

#[test]
fn load_from_read_only_directory_and_symlinked_config() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("nix-store");
    let ro_root = dir.path().join("ro-ox");
    fs::create_dir_all(&store).unwrap();
    fs::create_dir_all(&ro_root).unwrap();

    let store_cfg = store.join("config.toml");
    fs::write(&store_cfg, r#"default_model = "ro-model""#).unwrap();
    fs::set_permissions(&store_cfg, fs::Permissions::from_mode(0o444)).unwrap();

    let linked_cfg = ro_root.join("config.toml");
    std::os::unix::fs::symlink(&store_cfg, &linked_cfg).unwrap();
    fs::set_permissions(&ro_root, fs::Permissions::from_mode(0o555)).unwrap();

    let loaded = Config::load_from_file(&linked_cfg, &[]).unwrap();
    assert_eq!(loaded.config.default_model.as_deref(), Some("ro-model"));

    // Restore write bit so tempdir cleanup succeeds.
    fs::set_permissions(&ro_root, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&store_cfg, fs::Permissions::from_mode(0o644)).unwrap();
}

#[test]
fn merge_preserves_non_empty_scalars_across_layers() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    fs::write(
        root.join("config.toml"),
        indoc! {r#"
            default_model = "primary"
            session_mode = "plan"
            theme = "catppuccin-mocha"
        "#},
    )
    .unwrap();
    fs::create_dir_all(root.join("config.d")).unwrap();
    fs::write(
        root.join("config.d/10-override.toml"),
        indoc! {r#"
            default_model = "   "
            session_mode = "manual"
            theme = ""
        "#},
    )
    .unwrap();

    fs::write(root.join("config.d/20-empty.toml"), r#"session_mode = """#).unwrap();

    let loaded = Config::load_from_dir(root, &[]).unwrap();
    assert_eq!(
        loaded.config.session_mode,
        Some(crate::permissions::SessionMode::Manual)
    );
    assert_eq!(loaded.config.default_model.as_deref(), Some("primary"));
    assert_eq!(loaded.config.theme.as_deref(), Some("catppuccin-mocha"));
}

#[test]
fn statusline_and_tui_tables_deep_merge_across_layers() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("config.d")).unwrap();

    fs::write(
        root.join("config.toml"),
        indoc! {r#"
            [statusline]
            style = "powerline"
            custom = { nested = 1 }

            [statusline.context_thresholds]
            warn_pct = 60
            error_pct = 85

            [tui.layout]
            slots = ["header", "transcript", "input", "statusline"]

            [tui.chrome]
            density = "compact"
            activity_indicator = true
        "#},
    )
    .unwrap();
    fs::write(
        root.join("config.d/10-override.toml"),
        indoc! {r#"
            [statusline]
            enabled = false
            custom = "scalar-override"

            [statusline.context_thresholds]
            error_pct = 95

            [tui.layout]
            slots = ["transcript", "input"]

            [tui.chrome]
            activity_indicator = false
        "#},
    )
    .unwrap();

    let loaded = Config::load_from_dir(root, &[]).unwrap();
    assert_eq!(
        loaded.config.statusline.get("enabled"),
        Some(&toml::Value::Boolean(false))
    );
    assert_eq!(
        loaded.config.statusline.get("style"),
        Some(&toml::Value::String("powerline".into()))
    );
    assert_eq!(
        loaded.config.statusline.get("custom"),
        Some(&toml::Value::String("scalar-override".into()))
    );
    let thresholds = loaded.config.statusline["context_thresholds"]
        .as_table()
        .unwrap();
    assert_eq!(thresholds.get("warn_pct"), Some(&toml::Value::Integer(60)));
    assert_eq!(thresholds.get("error_pct"), Some(&toml::Value::Integer(95)));

    let layout = loaded.config.tui["layout"].as_table().unwrap();
    assert_eq!(
        layout.get("slots"),
        Some(&toml::Value::Array(vec![
            toml::Value::String("transcript".into()),
            toml::Value::String("input".into()),
        ]))
    );
    let chrome = loaded.config.tui["chrome"].as_table().unwrap();
    assert_eq!(
        chrome.get("density"),
        Some(&toml::Value::String("compact".into()))
    );
    assert_eq!(
        chrome.get("activity_indicator"),
        Some(&toml::Value::Boolean(false))
    );
}

#[test]
fn user_explicit_default_compaction_overrides_package_disable() {
    let dir = tempfile::tempdir().unwrap();
    let pkg = dir.path().join("pkg-compaction");
    let user_root = dir.path().join("user");
    fs::create_dir_all(&pkg).unwrap();
    fs::create_dir_all(&user_root).unwrap();

    fs::write(
        pkg.join("config.toml"),
        indoc! {"
            [compaction]
            enabled = false
            auto_compact_pct = 95
        "},
    )
    .unwrap();

    let pkg_path = pkg.display();
    fs::write(
        user_root.join("config.toml"),
        formatdoc! {r#"
            package_roots = ["{pkg_path}"]

            [compaction]
            enabled = true
        "#},
    )
    .unwrap();

    let loaded = Config::load_from_dir(&user_root, &[]).unwrap();
    assert!(loaded.config.compaction.enabled);
    assert_eq!(loaded.config.compaction.auto_compact_pct, 95);
}

#[test]
fn load_package_roots_precedence_resources_and_dedup() {
    let dir = tempfile::tempdir().unwrap();
    let pkg_a = dir.path().join("pkg-a");
    let pkg_b = dir.path().join("pkg-b");
    let user_root = dir.path().join("user");

    fs::create_dir_all(pkg_a.join("providers")).unwrap();
    fs::create_dir_all(pkg_a.join("skills")).unwrap();
    fs::create_dir_all(pkg_a.join("prompts")).unwrap();
    fs::create_dir_all(pkg_a.join("themes")).unwrap();
    fs::write(pkg_a.join("package.toml"), r#"name = "alpha""#).unwrap();
    fs::write(
        pkg_a.join("providers/shared.toml"),
        indoc! {r#"
            wire = "google"
            timeout_ms = 1000
        "#},
    )
    .unwrap();
    fs::write(pkg_a.join("AGENTS.md"), "# Alpha instructions").unwrap();
    fs::write(pkg_a.join("themes/custom.toml"), "# alpha theme").unwrap();

    fs::create_dir_all(pkg_b.join("providers")).unwrap();
    fs::create_dir_all(pkg_b.join("themes")).unwrap();
    fs::write(
        pkg_b.join("providers/shared.toml"),
        indoc! {r#"
            wire = "anthropic"
            timeout_ms = 2000
        "#},
    )
    .unwrap();
    fs::write(pkg_b.join("themes/custom.toml"), "# beta theme").unwrap();

    let pkg_a_link = dir.path().join("pkg-a-link");
    std::os::unix::fs::symlink(&pkg_a, &pkg_a_link).unwrap();

    fs::create_dir_all(&user_root).unwrap();
    let first_pkg = pkg_a.display();
    let linked_pkg = pkg_a_link.display();
    let second_pkg = pkg_b.display();
    let packages_toml = formatdoc! {r#"
        package_roots = ["{first_pkg}", "{linked_pkg}", "{second_pkg}"]
        default_model = "m1"
    "#};
    fs::write(user_root.join("config.toml"), packages_toml).unwrap();

    let loaded = Config::load_from_dir(&user_root, &[]).unwrap();
    assert_eq!(loaded.package_roots.len(), 2);
    assert_eq!(loaded.package_roots[0].name, "alpha");
    assert_eq!(loaded.package_roots[1].name, "pkg-b");

    assert_eq!(
        loaded.config.providers["shared"].wire,
        ProviderWire::Anthropic
    );
    assert_eq!(loaded.config.providers["shared"].timeout_ms, Some(2000));
    assert_eq!(
        loaded.resolve_theme("custom"),
        Some(pkg_b.join("themes/custom.toml").as_path())
    );
    assert_eq!(loaded.package_skill_dirs(), vec![pkg_a.join("skills")]);
    assert_eq!(loaded.prompt_dirs(), vec![pkg_a.join("prompts")]);
    assert_eq!(loaded.instruction_files(), vec![pkg_a.join("AGENTS.md")]);
}

#[test]
fn load_user_root_resources_append_after_package_roots_and_deduplicate_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let pkg_a = dir.path().join("pkg-a");
    let pkg_b = dir.path().join("pkg-b");
    let user_root = dir.path().join("user");

    fs::create_dir_all(pkg_a.join("skills")).unwrap();
    fs::create_dir_all(pkg_a.join("prompts")).unwrap();
    fs::write(pkg_a.join("AGENTS.md"), "# Pkg A").unwrap();

    fs::create_dir_all(pkg_b.join("skills")).unwrap();
    std::os::unix::fs::symlink(pkg_a.join("prompts"), pkg_b.join("prompts")).unwrap();
    std::os::unix::fs::symlink(pkg_a.join("AGENTS.md"), pkg_b.join("AGENTS.md")).unwrap();

    fs::create_dir_all(user_root.join("prompts")).unwrap();
    std::os::unix::fs::symlink(pkg_a.join("skills"), user_root.join("skills")).unwrap();
    fs::write(user_root.join("AGENTS.md"), "# User").unwrap();

    let first_pkg = pkg_a.display();
    let second_pkg = pkg_b.display();
    fs::write(
        user_root.join("config.toml"),
        format!(r#"package_roots = ["{first_pkg}", "{second_pkg}"]"#),
    )
    .unwrap();

    let loaded = Config::load_from_dir(&user_root, &[]).unwrap();
    assert_eq!(loaded.skills_dir, Some(user_root.join("skills")));
    assert_eq!(loaded.prompts_dir, Some(user_root.join("prompts")));
    assert_eq!(loaded.instructions_file, Some(user_root.join("AGENTS.md")));

    assert_eq!(
        loaded.package_skill_dirs(),
        vec![pkg_a.join("skills"), pkg_b.join("skills")]
    );
    assert_eq!(
        loaded.prompt_dirs(),
        vec![pkg_a.join("prompts"), user_root.join("prompts")]
    );
    assert_eq!(
        loaded.instruction_files(),
        vec![pkg_a.join("AGENTS.md"), user_root.join("AGENTS.md")]
    );
}

#[test]
fn load_package_roots_supports_relative_paths_and_valid_config_toml() {
    let dir = tempfile::tempdir().unwrap();
    let pkg = dir.path().join("pkg-rel");
    let user_root = dir.path().join("user");
    fs::create_dir_all(pkg.join("config.d")).unwrap();
    fs::create_dir_all(&user_root).unwrap();

    fs::write(
        pkg.join("config.toml"),
        indoc! {r#"
            [providers.rel]
            wire = "openai"

            [tui]
            preset = "nerd"

            [statusline]
            style = "minimal"

            [keybindings]
            quit = "Ctrl+Q"

            [compaction]
            auto_compact_pct = 80

            [attachments.converters]
            "application/pdf" = "pdf-plugin"
        "#},
    )
    .unwrap();
    fs::write(
        user_root.join("config.toml"),
        r#"package_roots = ["../pkg-rel"]"#,
    )
    .unwrap();

    let loaded = Config::load_from_dir(&user_root, &[]).unwrap();
    assert_eq!(loaded.package_roots.len(), 1);
    assert_eq!(loaded.config.providers["rel"].wire, ProviderWire::OpenAi);
    assert_eq!(
        loaded.config.tui.get("preset"),
        Some(&toml::Value::String("nerd".into()))
    );
    assert_eq!(
        loaded.config.statusline.get("style"),
        Some(&toml::Value::String("minimal".into()))
    );
    assert_eq!(
        loaded.config.keybindings.get("quit"),
        Some(&toml::Value::String("Ctrl+Q".into()))
    );
    assert_eq!(loaded.config.compaction.auto_compact_pct, 80);
    assert_eq!(
        loaded
            .config
            .attachments
            .converters
            .get("application/pdf")
            .map(String::as_str),
        Some("pdf-plugin")
    );
    assert!(
        loaded
            .sources
            .iter()
            .any(|p| p.ends_with("pkg-rel/config.toml"))
    );
}

#[test]
fn package_root_rejects_scalar_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let pkg = dir.path().join("bad-pkg");
    let user_root = dir.path().join("user");
    fs::create_dir_all(pkg.join("config.d")).unwrap();
    fs::create_dir_all(&user_root).unwrap();

    fs::write(
        user_root.join("config.toml"),
        format!(r#"package_roots = ["{}"]"#, pkg.display()),
    )
    .unwrap();

    let cases = [
        (
            "default_model",
            "config.toml",
            r#"default_model = "hijack""#,
        ),
        ("max_stop_blocks", "config.toml", "max_stop_blocks = 10"),
        (
            "max_parallel_tool_calls",
            "config.toml",
            "max_parallel_tool_calls = 4",
        ),
        ("theme", "config.toml", r#"theme = "hijack""#),
        (
            "attachments.policy",
            "config.toml",
            indoc! {r#"
                [attachments]
                policy = "native_only"
            "#},
        ),
        (
            "attachments.max_bytes",
            "config.toml",
            indoc! {"
                [attachments]
                max_bytes = 1024
            "},
        ),
        (
            "package_roots",
            "config.toml",
            r#"package_roots = ["/tmp/nested"]"#,
        ),
        (
            "acp",
            "config.toml",
            indoc! {"
                [acp]
                proxy_client_capabilities = false
            "},
        ),
        (
            "daemon",
            "config.toml",
            indoc! {"
                [daemon]
                enabled = true
            "},
        ),
        (
            "sandbox",
            "config.toml",
            indoc! {"
                [sandbox]
                enabled = false
            "},
        ),
        (
            "default_profile",
            "config.toml",
            r#"default_profile = "hijack""#,
        ),
        ("session_mode", "config.toml", r#"session_mode = "yolo""#),
        ("theme", "config.d/01-bad.toml", r#"theme = "hijack""#),
    ];

    for (expected_field, rel_path, content) in cases {
        let target = pkg.join(rel_path);
        fs::write(&target, content).unwrap();
        let err = Config::load_from_dir(&user_root, &[]).unwrap_err();
        assert!(
            matches!(
                err,
                ConfigError::PackageScalarOverride { field, .. } if field == expected_field
            ),
            "expected PackageScalarOverride for `{expected_field}` in `{rel_path}`, got {err:?}"
        );
        assert!(
            err.to_string().contains(rel_path),
            "expected error `{err}` to reference `{rel_path}`"
        );
        fs::remove_file(&target).unwrap();
    }
}

#[test]
fn load_preserves_default_profile_on_blank_overlay_and_merges_model_roles_fragments() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("config.d")).unwrap();

    fs::write(
        root.join("config.toml"),
        indoc! {r#"
            default_profile = "coding"

            [model_roles]
            mini = "base-fast"
            flagship = "base-smart"
        "#},
    )
    .unwrap();
    fs::write(
        root.join("config.d/10-overlay.toml"),
        indoc! {r#"
            default_profile = "   "

            [model_roles]
            mini = "override-fast"
            prose = "writer-model"
        "#},
    )
    .unwrap();

    let loaded = Config::load_from_file(&root.join("config.toml"), &[]).unwrap();
    assert_eq!(loaded.config.default_profile.as_deref(), Some("coding"));
    assert_eq!(
        loaded.config.model_roles,
        BTreeMap::from([
            ("flagship".to_owned(), "base-smart".to_owned()),
            ("mini".to_owned(), "override-fast".to_owned()),
            ("prose".to_owned(), "writer-model".to_owned()),
        ])
    );
}

#[test]
fn load_package_roots_reports_broken_and_cyclic_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let user_root = dir.path().join("user");
    fs::create_dir_all(&user_root).unwrap();

    let broken = dir.path().join("broken-pkg");
    std::os::unix::fs::symlink(dir.path().join("missing-target"), &broken).unwrap();
    fs::write(
        user_root.join("config.toml"),
        format!(r#"package_roots = ["{}"]"#, broken.display()),
    )
    .unwrap();
    let err = Config::load_from_dir(&user_root, &[]).unwrap_err();
    assert!(matches!(err, ConfigError::ReadDir { .. }));
    assert!(err.to_string().contains(&broken.display().to_string()));

    let loop_a = dir.path().join("loop-a");
    let loop_b = dir.path().join("loop-b");
    std::os::unix::fs::symlink(&loop_b, &loop_a).unwrap();
    std::os::unix::fs::symlink(&loop_a, &loop_b).unwrap();
    fs::write(
        user_root.join("config.toml"),
        format!(r#"package_roots = ["{}"]"#, loop_a.display()),
    )
    .unwrap();
    let err = Config::load_from_dir(&user_root, &[]).unwrap_err();
    assert!(matches!(err, ConfigError::ReadDir { .. }));
}

#[test]
fn load_plugins_parses_opaque_config_and_defaults_omitted_to_null() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("plugins")).unwrap();

    fs::write(
        root.join("config.toml"),
        indoc! {r#"
            [[plugins]]
            name = "inline-configured"
            command = ["ox-plugin-inline"]

            [plugins.config]
            endpoint = "https://example.com/api"
            retries = 3
            tags = ["alpha", "beta"]

            [[plugins]]
            name = "inline-bare"
            command = ["ox-plugin-bare"]
        "#},
    )
    .unwrap();
    fs::write(
        root.join("plugins/fragment.toml"),
        indoc! {r#"
            name = "fragment-configured"
            command = ["ox-plugin-fragment"]

            [config]
            enabled = true
            nested = { mode = "strict" }
        "#},
    )
    .unwrap();

    let loaded = Config::load_from_dir(root, &[]).unwrap();

    assert_eq!(loaded.config.plugins.len(), 3);
    assert_eq!(loaded.config.plugins[0].name, "inline-configured");
    assert_eq!(
        loaded.config.plugins[0].config,
        serde_json::json!({
            "endpoint": "https://example.com/api",
            "retries": 3,
            "tags": ["alpha", "beta"],
        })
    );
    assert_eq!(loaded.config.plugins[1].name, "inline-bare");
    assert_eq!(loaded.config.plugins[1].config, serde_json::Value::Null);
    assert_eq!(loaded.config.plugins[2].name, "fragment-configured");
    assert_eq!(
        loaded.config.plugins[2].config,
        serde_json::json!({
            "enabled": true,
            "nested": { "mode": "strict" },
        })
    );
}

#[test]
fn tui_preset_discovery_in_config_root_and_package_roots_precedence() {
    let dir = tempfile::tempdir().unwrap();
    let pkg_a = dir.path().join("pkg-a");
    let pkg_b = dir.path().join("pkg-b");
    let user_root = dir.path().join("user");

    fs::create_dir_all(pkg_a.join("tui")).unwrap();
    fs::create_dir_all(pkg_b.join("tui")).unwrap();
    fs::create_dir_all(user_root.join("tui")).unwrap();

    fs::write(pkg_a.join("tui/only-a.toml"), "# pkg-a preset").unwrap();
    fs::write(pkg_a.join("tui/shared.toml"), "# pkg-a shared").unwrap();
    fs::write(pkg_b.join("tui/shared.toml"), "# pkg-b shared").unwrap();
    fs::write(pkg_b.join("tui/override-me.toml"), "# pkg-b override").unwrap();
    fs::write(user_root.join("tui/override-me.toml"), "# user override").unwrap();
    fs::write(user_root.join("tui/user-only.toml"), "# user only").unwrap();

    let first_pkg = pkg_a.display();
    let second_pkg = pkg_b.display();
    fs::write(
        user_root.join("config.toml"),
        format!(r#"package_roots = ["{first_pkg}", "{second_pkg}"]"#),
    )
    .unwrap();

    let loaded = Config::load_from_dir(&user_root, &[]).unwrap();

    let expected = [
        ("only-a", Some(pkg_a.join("tui/only-a.toml"))),
        ("shared", Some(pkg_b.join("tui/shared.toml"))),
        ("override-me", Some(user_root.join("tui/override-me.toml"))),
        ("user-only", Some(user_root.join("tui/user-only.toml"))),
        ("missing", None),
    ];
    for (stem, expected_path) in expected {
        assert_eq!(
            loaded.resolve_tui_preset(stem),
            expected_path.as_deref(),
            "stem `{stem}`"
        );
    }
}

#[test]
fn load_reports_missing_and_malformed_files() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.toml");
    let err = Config::load_from_file(&missing, &[]).unwrap_err();
    assert!(matches!(err, ConfigError::ReadFile { .. }));
    assert!(err.to_string().contains(&missing.display().to_string()));

    let secret = "sk-synthetic-loader-secret-45678";
    let bad = dir.path().join("bad.toml");
    fs::write(
        &bad,
        formatdoc! {r#"
            [providers.demo]
            wire = "openai"
            api_key = "{secret}" [unclosed
        "#},
    )
    .unwrap();
    let err = Config::load_from_file(&bad, &[]).unwrap_err();
    let rendered = err.to_string();
    assert!(matches!(err, ConfigError::ParseFile { .. }));
    assert!(rendered.contains(&bad.display().to_string()));
    assert!(rendered.contains("line 3, column "));
    assert!(
        !rendered.contains(secret),
        "ConfigError::ParseFile leaked inline credential: {rendered}"
    );
    assert!(
        !format!("{err:?}").contains(secret),
        "ConfigError::ParseFile Debug leaked inline credential"
    );

    let schema_secret = "sk-synthetic-layered-schema-sentinel-77777";
    let schema_dir = tempfile::tempdir().unwrap();
    let schema_cfg = schema_dir.path().join("config.toml");
    fs::write(
        &schema_cfg,
        formatdoc! {r#"
            [providers.good]
            wire = "openai"
            api_key = "valid-key"

            [providers.broken]
            wire = "openai"
            auth_command = "helper --token {schema_secret}"
        "#},
    )
    .unwrap();
    let schema_err = Config::load_from_file(&schema_cfg, &[]).unwrap_err();
    let schema_rendered = schema_err.to_string();
    assert!(matches!(schema_err, ConfigError::Toml(_)));
    assert!(
        schema_rendered.contains("in `providers.broken.auth_command`")
            && schema_rendered.contains(r#"string "<redacted>""#)
            && schema_rendered.contains("expected a sequence"),
        "expected key path and redacted schema error: {schema_rendered}"
    );
    assert!(
        !schema_rendered.contains(schema_secret)
            && !format!("{schema_err:?}").contains(schema_secret),
        "layered TOML schema error leaked credential: {schema_rendered}"
    );
}

#[test]
fn load_merges_toml_and_markdown_profiles_with_whole_key_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let pkg_a = dir.path().join("pkg-a");
    let pkg_b = dir.path().join("pkg-b");
    let user_root = dir.path().join("user");
    fs::create_dir_all(pkg_a.join("profiles")).unwrap();
    fs::create_dir_all(pkg_b.join("profiles")).unwrap();
    fs::create_dir_all(user_root.join("profiles")).unwrap();

    fs::write(
        pkg_a.join("profiles/shared.toml"),
        indoc! {r#"
            description = "from pkg_a toml"
            model = "pkg-a-model"
            read_only = true
            tools = ["read", "grep"]
        "#},
    )
    .unwrap();
    fs::write(
        pkg_a.join("profiles/shared.md"),
        indoc! {"
            ---
            description: from pkg_a md
            model: pkg-a-md-model
            ---
            Markdown body from pkg_a.
        "},
    )
    .unwrap();
    fs::write(
        pkg_b.join("profiles/reviewer.md"),
        indoc! {"
            ---
            name: reviewer
            description: pkg_b reviewer
            read_only: true
            max_turns: 4
            skills:
              - rust
            ---
            Review from pkg_b.
        "},
    )
    .unwrap();

    let first_pkg = pkg_a.display();
    let second_pkg = pkg_b.display();
    fs::write(
        user_root.join("config.toml"),
        formatdoc! {r#"
            package_roots = ["{first_pkg}", "{second_pkg}"]

            [profiles]
            shared = "user-shorthand"
        "#},
    )
    .unwrap();
    fs::write(
        user_root.join("profiles/local.md"),
        indoc! {"
            ---
            description: local profile
            ---
            Local system prompt.
        "},
    )
    .unwrap();

    let loaded = Config::load_from_dir(&user_root, &[]).unwrap();

    // User shorthand replaces pkg_a's full profile as a whole key without leaking old fields.
    let shared = loaded.config.profile("shared").expect("shared profile");
    assert_eq!(shared.model.as_deref(), Some("user-shorthand"));
    assert_eq!(shared.description, None);
    assert!(!shared.read_only);
    assert_eq!(shared.tools, None);
    assert_eq!(shared.system_prompt, None);

    let reviewer = loaded.config.profile("reviewer").expect("reviewer profile");
    assert_eq!(reviewer.description.as_deref(), Some("pkg_b reviewer"));
    assert!(reviewer.read_only);
    assert_eq!(reviewer.max_turns, Some(4));
    assert_eq!(reviewer.skills, vec!["rust".to_owned()]);
    assert_eq!(
        reviewer.system_prompt.as_deref(),
        Some("Review from pkg_b.")
    );

    let local = loaded.config.profile("local").expect("local profile");
    assert_eq!(local.description.as_deref(), Some("local profile"));
    assert_eq!(local.model, None);
    assert_eq!(local.system_prompt.as_deref(), Some("Local system prompt."));

    // Within pkg_a alone, profiles/*.md overrides profiles/*.toml for the same key.
    let pkg_a_only = Config::load_from_dir(&pkg_a, &[]).unwrap();
    let pkg_a_shared = pkg_a_only.config.profile("shared").expect("pkg_a shared");
    assert_eq!(pkg_a_shared.model.as_deref(), Some("pkg-a-md-model"));
    assert_eq!(pkg_a_shared.description.as_deref(), Some("from pkg_a md"));
    assert!(!pkg_a_shared.read_only);
    assert_eq!(
        pkg_a_shared.system_prompt.as_deref(),
        Some("Markdown body from pkg_a.")
    );
}

#[test]
fn load_layered_config_merges_attachments_and_compaction_tables() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    fs::write(
        root.join("config.toml"),
        indoc! {r#"
            [attachments]
            policy = "auto"
            max_bytes = 2048

            [attachments.converters]
            "application/pdf" = "base-pdf"

            [compaction]
            enabled = true
            auto_compact_pct = 85
            threshold_tokens = 500000
            reserve_tokens = 4096
        "#},
    )
    .unwrap();

    fs::create_dir_all(root.join("config.d")).unwrap();
    fs::write(
        root.join("config.d/10-override.toml"),
        indoc! {r#"
            [attachments]
            policy = "plugin_first"
            max_bytes = 1048576

            [attachments.converters]
            "video/*" = "ffmpeg-plugin"

            [compaction]
            enabled = false
            auto_compact_pct = 75
            threshold_tokens = 0
            reserve_tokens = 8192
            keep_recent_tokens = 12000
            max_attempts = 5
            compact_prompt_append = "Preserve exact error traces."
        "#},
    )
    .unwrap();

    let loaded = Config::load_from_dir(root, &[]).unwrap();
    assert_eq!(
        loaded.config.attachments.policy,
        crate::config::AttachmentPolicy::PluginFirst
    );
    assert_eq!(loaded.config.attachments.max_bytes, 1_048_576);
    assert_eq!(
        loaded
            .config
            .attachments
            .converters
            .get("application/pdf")
            .map(String::as_str),
        Some("base-pdf")
    );
    assert_eq!(
        loaded
            .config
            .attachments
            .converters
            .get("video/*")
            .map(String::as_str),
        Some("ffmpeg-plugin")
    );

    assert!(!loaded.config.compaction.enabled);
    assert_eq!(loaded.config.compaction.auto_compact_pct, 75);
    assert_eq!(loaded.config.compaction.threshold_tokens, 0);
    assert_eq!(
        loaded.config.compaction.effective_threshold(1_000_000),
        750_000
    );
    assert_eq!(loaded.config.compaction.reserve_tokens, 8_192);
    assert_eq!(loaded.config.compaction.keep_recent_tokens, 12_000);
    assert_eq!(loaded.config.compaction.max_attempts, 5);
    assert_eq!(
        loaded.config.compaction.compact_prompt_append.as_deref(),
        Some("Preserve exact error traces.")
    );
}

#[test]
fn package_manifest_parses_full_metadata_and_ignores_unknown_fields() {
    let manifest: PackageManifest = toml::from_str(indoc! {r#"
        name = "default"
        version = "0.2.0-rc.1"
        description = "Example bundled resources"
        license = "MIT"
        authors = ["example-org"]
        homepage = "https://example.com/ox"
        repository = "https://example.com/org/oxide-code"
        min_ox_version = "0.2.0-rc.1"
        future_field = "ignored"
    "#})
    .unwrap();

    assert_eq!(manifest.name.as_deref(), Some("default"));
    assert_eq!(manifest.version.as_deref(), Some("0.2.0-rc.1"));
    assert_eq!(
        manifest.description.as_deref(),
        Some("Example bundled resources")
    );
    assert_eq!(manifest.license.as_deref(), Some("MIT"));
    assert_eq!(manifest.authors, vec!["example-org"]);
    assert_eq!(manifest.homepage.as_deref(), Some("https://example.com/ox"));
    assert_eq!(
        manifest.repository.as_deref(),
        Some("https://example.com/org/oxide-code")
    );
    assert_eq!(manifest.min_ox_version.as_deref(), Some("0.2.0-rc.1"));
}

#[test]
fn package_manifest_min_ox_version_checks_semver_and_prereleases() {
    let check = |min: Option<&str>, current: &str| {
        let manifest = PackageManifest {
            min_ox_version: min.map(ToOwned::to_owned),
            ..PackageManifest::default()
        };
        manifest.check_min_ox_version(current)
    };

    assert_eq!(check(None, "0.2.0-rc.1"), VersionCompatibility::Compatible);
    assert_eq!(
        check(Some("  "), "0.2.0-rc.1"),
        VersionCompatibility::Compatible
    );
    assert_eq!(
        check(Some("0.2.0"), "dev"),
        VersionCompatibility::Compatible
    );
    assert_eq!(
        check(Some("0.2.0-rc.1"), "0.2.0-rc.1"),
        VersionCompatibility::Compatible
    );
    assert_eq!(
        check(Some("0.2.0-rc.1"), "0.2.0"),
        VersionCompatibility::Compatible
    );
    assert_eq!(
        check(Some("0.2.0-rc.1+build.9"), "0.2.0-rc.1+build.1"),
        VersionCompatibility::Compatible
    );
    assert_eq!(
        check(Some("0.2.0"), "0.2.0-rc.1"),
        VersionCompatibility::TooOld {
            required: "0.2.0".to_owned(),
            current: "0.2.0-rc.1".to_owned(),
        }
    );
    assert_eq!(
        check(Some("not-a-version"), "0.2.0-rc.1"),
        VersionCompatibility::InvalidRequirement("not-a-version".to_owned())
    );
}

#[test]
fn discover_bundled_package_dirs_orders_filters_and_deduplicates() {
    let dir = tempfile::tempdir().unwrap();
    let prefix = dir.path().join("install");
    let exe_dir = prefix.join("bin");
    let xdg_data_dir_a = dir.path().join("xdg-data-dir-a");
    let xdg_data_dir_b = dir.path().join("xdg-data-dir-b");
    let xdg_data_home = dir.path().join("xdg-data-home");

    let write_pkg = |path: &Path| {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("package.toml"), r#"name = "pkg""#).unwrap();
    };

    let exe_pkg = exe_dir.join("packages/01-exe");
    let share_pkg_b = prefix.join("share/ox/packages/02b-share");
    let share_pkg_a = prefix.join("share/ox/packages/02a-share");
    let second_data_dir_pkg = xdg_data_dir_b.join("ox/packages/03-dir-b");
    let first_data_dir_pkg = xdg_data_dir_a.join("ox/packages/04-dir-a");
    let home_pkg = xdg_data_home.join("ox/packages/05-home");

    for pkg in [
        &exe_pkg,
        &share_pkg_b,
        &share_pkg_a,
        &second_data_dir_pkg,
        &first_data_dir_pkg,
        &home_pkg,
    ] {
        write_pkg(pkg);
    }

    // Non-package entries (missing package.toml, hidden directory, regular file) must be ignored.
    fs::create_dir_all(exe_dir.join("packages/no-manifest")).unwrap();
    write_pkg(&exe_dir.join("packages/.hidden"));
    fs::write(exe_dir.join("packages/README.md"), "not a dir").unwrap();

    // Symlink duplicate of exe_pkg in xdg_data_home must be deduplicated by canonical path.
    std::os::unix::fs::symlink(&exe_pkg, xdg_data_home.join("ox/packages/99-dup")).unwrap();

    let discovered = discover_bundled_package_dirs(
        Some(&exe_dir),
        &[xdg_data_dir_a, xdg_data_dir_b],
        Some(&xdg_data_home),
    );
    assert_eq!(
        discovered,
        vec![
            exe_pkg,
            share_pkg_a,
            share_pkg_b,
            second_data_dir_pkg,
            first_data_dir_pkg,
            home_pkg,
        ]
    );
}

#[test]
fn discover_bundled_package_dirs_deduplicates_same_name_across_layers() {
    let dir = tempfile::tempdir().unwrap();
    let prefix = dir.path().join("install");
    let exe_dir = prefix.join("bin");
    let xdg_data_home = dir.path().join("xdg-data-home");

    let write_pkg = |path: &Path, name: &str| {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("package.toml"), format!(r#"name = "{name}""#)).unwrap();
    };

    let share_default = prefix.join("share/ox/packages/default");
    let share_essentials = prefix.join("share/ox/packages/essentials");
    let share_extra = prefix.join("share/ox/packages/extra");
    let home_default = xdg_data_home.join("ox/packages/default");
    let home_essentials = xdg_data_home.join("ox/packages/essentials");

    write_pkg(&share_default, "default");
    write_pkg(&share_essentials, "essentials");
    write_pkg(&share_extra, "extra");
    write_pkg(&home_default, "default");
    write_pkg(&home_essentials, "essentials");

    let discovered = discover_bundled_package_dirs(Some(&exe_dir), &[], Some(&xdg_data_home));
    assert_eq!(discovered, vec![share_extra, home_default, home_essentials]);
}

#[test]
fn bundled_packages_load_at_lowest_precedence_and_support_bundled_only_mode() {
    let dir = tempfile::tempdir().unwrap();
    let bundled_pkg = dir.path().join("bundled-default");
    let explicit_pkg = dir.path().join("explicit-pkg");
    let user_root = dir.path().join("user");

    for subdir in ["skills", "prompts"] {
        fs::create_dir_all(bundled_pkg.join(subdir)).unwrap();
    }
    write_test_file(
        &bundled_pkg,
        "package.toml",
        indoc! {r#"
            name = "default"
            version = "0.2.0-rc.1"
            description = "Bundled default"
        "#},
    );
    write_test_file(
        &bundled_pkg,
        "profiles/helper.toml",
        r#"system_prompt = "bundled""#,
    );
    write_test_file(&bundled_pkg, "themes/base.toml", "# bundled");
    write_test_file(&bundled_pkg, "AGENTS.md", "bundled agents");

    fs::create_dir_all(explicit_pkg.join("skills")).unwrap();
    write_test_file(&explicit_pkg, "package.toml", r#"name = "explicit""#);
    write_test_file(
        &explicit_pkg,
        "profiles/helper.toml",
        r#"system_prompt = "explicit""#,
    );
    write_test_file(&explicit_pkg, "themes/base.toml", "# explicit");

    fs::create_dir_all(user_root.join("skills")).unwrap();
    write_test_file(
        &user_root,
        "config.toml",
        &format!(r#"package_roots = ["{}"]"#, explicit_pkg.display()),
    );

    let loaded = Config::load_from_dir(&user_root, std::slice::from_ref(&bundled_pkg)).unwrap();
    assert!(loaded.has_user_config);
    assert_eq!(loaded.package_roots.len(), 2);
    assert_eq!(loaded.package_roots[0].name, "default");
    assert_eq!(loaded.package_roots[0].origin, PackageOrigin::Bundled);
    assert_eq!(
        loaded.package_roots[0].manifest.version.as_deref(),
        Some("0.2.0-rc.1")
    );
    assert_eq!(loaded.package_roots[1].name, "explicit");
    assert_eq!(loaded.package_roots[1].origin, PackageOrigin::Explicit);
    assert_eq!(
        loaded.config.profiles["helper"].system_prompt.as_deref(),
        Some("explicit")
    );
    assert_eq!(
        loaded.resolve_theme("base"),
        Some(explicit_pkg.join("themes/base.toml").as_path())
    );
    assert_eq!(
        loaded.package_skill_dirs(),
        vec![bundled_pkg.join("skills"), explicit_pkg.join("skills")]
    );

    // Empty user directory must keep has_user_config = false while still loading bundled packages.
    let empty_user = dir.path().join("empty-user");
    fs::create_dir_all(&empty_user).unwrap();
    let empty_loaded =
        Config::load_from_dir(&empty_user, std::slice::from_ref(&bundled_pkg)).unwrap();
    assert!(!empty_loaded.has_user_config);
    assert_eq!(empty_loaded.package_roots.len(), 1);
    assert_eq!(
        empty_loaded.package_skill_dirs(),
        vec![bundled_pkg.join("skills")]
    );

    // Bundled-only mode (no user config directory at all), including multiple bundled packages.
    let essentials = dir.path().join("bundled-essentials");
    fs::create_dir_all(essentials.join("skills")).unwrap();
    write_test_file(&essentials, "package.toml", r#"name = "essentials""#);

    let bundled_only =
        Config::load_bundled_only(&[bundled_pkg.clone(), essentials.clone()]).unwrap();
    assert!(!bundled_only.has_user_config);
    assert_eq!(bundled_only.package_roots.len(), 2);
    assert_eq!(bundled_only.package_roots[0].name, "default");
    assert_eq!(bundled_only.package_roots[1].name, "essentials");
    assert_eq!(
        bundled_only.package_skill_dirs(),
        vec![bundled_pkg.join("skills"), essentials.join("skills")]
    );
    assert_eq!(
        bundled_only.config.profiles["helper"]
            .system_prompt
            .as_deref(),
        Some("bundled")
    );
    assert_eq!(
        bundled_only.instruction_files(),
        vec![bundled_pkg.join("AGENTS.md")]
    );
}

#[test]
fn explicit_package_root_aliasing_bundled_package_elevates_precedence_and_origin() {
    let dir = tempfile::tempdir().unwrap();
    let bundled_a = dir.path().join("bundled-a");
    let bundled_b = dir.path().join("bundled-b");
    let user_root = dir.path().join("user");

    for (pkg, name, prompt) in [
        (&bundled_a, "pkg-a", "from a"),
        (&bundled_b, "pkg-b", "from b"),
    ] {
        fs::create_dir_all(pkg.join("profiles")).unwrap();
        fs::write(pkg.join("package.toml"), format!(r#"name = "{name}""#)).unwrap();
        fs::write(
            pkg.join("profiles/shared.toml"),
            format!(r#"system_prompt = "{prompt}""#),
        )
        .unwrap();
    }

    let symlink_a = dir.path().join("linked-a");
    std::os::unix::fs::symlink(&bundled_a, &symlink_a).unwrap();

    fs::create_dir_all(&user_root).unwrap();
    fs::write(
        user_root.join("config.toml"),
        format!(r#"package_roots = ["{}"]"#, symlink_a.display()),
    )
    .unwrap();

    // Bundled order is [bundled_a, bundled_b], so bundled_b would normally beat bundled_a.
    // Explicitly declaring linked-a must elevate bundled_a above bundled_b as Explicit.
    let loaded = Config::load_from_dir(&user_root, &[bundled_a, bundled_b]).unwrap();
    assert_eq!(loaded.package_roots.len(), 2);
    assert_eq!(loaded.package_roots[0].name, "pkg-b");
    assert_eq!(loaded.package_roots[0].origin, PackageOrigin::Bundled);
    assert_eq!(loaded.package_roots[1].name, "pkg-a");
    assert_eq!(loaded.package_roots[1].origin, PackageOrigin::Explicit);
    assert_eq!(
        loaded.config.profiles["shared"].system_prompt.as_deref(),
        Some("from a")
    );
}

#[test]
fn load_from_dir_validates_layered_provider_proxy_config() {
    let dir = tempfile::tempdir().unwrap();
    write_test_file(
        dir.path(),
        "config.toml",
        indoc! {r#"
            [providers.corp]
            wire = "openai"
            no_proxy = true
        "#},
    );
    write_test_file(
        dir.path(),
        "config.d/10-proxy.toml",
        indoc! {r#"
            [providers.corp]
            wire = "openai"
            proxy_url = "http://proxy.example.invalid:8080"
        "#},
    );

    // Named map layers replace whole provider entries, so overriding no_proxy with proxy_url works.
    let loaded =
        Config::load_from_dir(dir.path(), &[]).expect("provider replacement should succeed");
    assert!(!loaded.config.providers["corp"].no_proxy);
    assert_eq!(
        loaded.config.providers["corp"].proxy_url.as_deref(),
        Some("http://proxy.example.invalid:8080")
    );

    // A conflicting provider drop-in fails Config::validate in Config::load_from_dir.
    write_test_file(
        dir.path(),
        "providers/corp.toml",
        indoc! {r#"
            wire = "openai"
            no_proxy = true
            proxy_url = "http://proxy.example.invalid:8080"
        "#},
    );
    let err = Config::load_from_dir(dir.path(), &[])
        .expect_err("conflicting no_proxy + proxy_url in provider drop-in must fail");
    assert!(
        matches!(
            err,
            ConfigError::ProxyConfig(ref msg)
                if msg.contains("provider `corp`") && msg.contains("no_proxy")
        ),
        "unexpected error: {err:?}"
    );
}

fn write_test_file(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}
