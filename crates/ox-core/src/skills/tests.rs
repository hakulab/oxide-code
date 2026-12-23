use indoc::indoc;
use tempfile::TempDir;

use super::*;

#[test]
fn parse_skill_content_parses_activation_and_matchers() {
    let path = Path::new("/skills/rust/SKILL.md");
    let content = indoc! {"
        ---
        name: rust-rules
        description: Rust coding rules
        activation: always
        on-files:
          - '*.rs'
          - Cargo.toml
          - 'docs/*'
        on-tools:
          - edit
          - write
          - 'mcp__*'
        ---

        Always run clippy.
    "};
    let (skill, _) = parse_skill_content(path, content).expect("parse extended frontmatter");

    assert_eq!(skill.activation, SkillActivation::Always);
    assert!(!skill.user_invocable);
    assert_eq!(skill.on_files, vec!["*.rs", "Cargo.toml", "docs/*"]);
    assert_eq!(skill.on_tools, vec!["edit", "write", "mcp__*"]);
    assert_eq!(skill.on_match, SkillMatchMode::All);

    let (explicit_true, _) = parse_skill_content(
        path,
        indoc! {"
            ---
            name: always-invocable
            description: Always active yet user-invocable
            activation: always
            user-invocable: true
            ---

            Body.
        "},
    )
    .expect("parse explicit user-invocable true");
    assert!(explicit_true.user_invocable);

    let (explicit_false, _) = parse_skill_content(
        path,
        indoc! {"
            ---
            name: hidden-skill
            description: On-demand but not user-invocable
            activation: on-demand
            user-invocable: false
            ---

            Body.
        "},
    )
    .expect("parse explicit user-invocable false");
    assert_eq!(explicit_false.activation, SkillActivation::OnDemand);
    assert!(!explicit_false.user_invocable);

    assert!(skill.matches_file("src/main.rs"));
    assert!(skill.matches_file("crates/ox-core/Cargo.toml"));
    assert!(skill.matches_file("docs/reference/skills.md"));
    assert!(!skill.matches_file("README.md"));

    assert!(skill.matches_tool("edit"));
    assert!(skill.matches_tool("mcp__git_diff"));
    assert!(!skill.matches_tool("bash"));

    assert!(skill.matches_tool_call("edit", Some("src/lib.rs")));
    assert!(!skill.matches_tool_call("bash", Some("src/lib.rs")));
    assert!(!skill.matches_tool_call("write", None));
    assert!(!skill.matches_tool_call("edit", Some("README.md")));
    assert!(!skill.matches_tool_call("bash", Some("README.md")));
}

#[test]
fn matches_tool_call_respects_on_match_combinator_and_single_matchers() {
    let path = Path::new("/skills/matchers/SKILL.md");

    let (default_all, _) = parse_skill_content(
        path,
        indoc! {"
            ---
            name: code-layout
            description: Layout rules for edited files
            on-files: ['**/*']
            on-tools: ['edit', 'write']
            ---

            Format cleanly.
        "},
    )
    .expect("parse default on-match");
    assert_eq!(default_all.on_match, SkillMatchMode::All);

    let (explicit_all, _) = parse_skill_content(
        path,
        indoc! {"
            ---
            name: rust-all
            description: Explicitly require both Rust files and edit tools
            on-files: ['*.rs']
            on-tools: ['edit']
            on-match: all
            ---

            Rust all guidance.
        "},
    )
    .expect("parse explicit on-match all");
    assert_eq!(explicit_all.on_match, SkillMatchMode::All);

    let (explicit_any, _) = parse_skill_content(
        path,
        indoc! {"
            ---
            name: rust-any
            description: Match either Rust files or edit tools
            on-files: ['*.rs']
            on-tools: ['edit']
            on-match: any
            ---

            Rust guidance.
        "},
    )
    .expect("parse explicit on-match any");
    assert_eq!(explicit_any.on_match, SkillMatchMode::Any);

    let (files_only, _) = parse_skill_content(
        path,
        indoc! {"
            ---
            name: files-only
            description: Only on-files configured
            on-files: ['**/*']
            ---

            Files only.
        "},
    )
    .expect("parse files-only skill");

    let (tools_only, _) = parse_skill_content(
        path,
        indoc! {"
            ---
            name: tools-only
            description: Only on-tools configured
            on-tools: ['edit']
            ---

            Tools only.
        "},
    )
    .expect("parse tools-only skill");

    let (no_matchers, _) = parse_skill_content(
        path,
        indoc! {"
            ---
            name: manual-only
            description: No auto-load matchers
            ---

            Manual only.
        "},
    )
    .expect("parse manual-only skill");

    let cases = [
        (
            "default all: nested file + edit",
            &default_all,
            "edit",
            Some("src/lib.rs"),
            true,
        ),
        (
            "default all: root-level file matches **/*",
            &default_all,
            "write",
            Some("README.md"),
            true,
        ),
        (
            "default all: file matches but tool does not",
            &default_all,
            "read",
            Some("src/lib.rs"),
            false,
        ),
        (
            "default all: tool matches but no file path",
            &default_all,
            "edit",
            None,
            false,
        ),
        (
            "explicit all: both match",
            &explicit_all,
            "edit",
            Some("src/lib.rs"),
            true,
        ),
        (
            "explicit all: only file matches",
            &explicit_all,
            "read",
            Some("src/lib.rs"),
            false,
        ),
        (
            "explicit any: both match",
            &explicit_any,
            "edit",
            Some("src/lib.rs"),
            true,
        ),
        (
            "explicit any: only file matches",
            &explicit_any,
            "read",
            Some("src/lib.rs"),
            true,
        ),
        (
            "explicit any: only tool matches",
            &explicit_any,
            "edit",
            Some("README.md"),
            true,
        ),
        (
            "explicit any: only tool matches with no path",
            &explicit_any,
            "edit",
            None,
            true,
        ),
        (
            "explicit any: neither matches",
            &explicit_any,
            "read",
            Some("README.md"),
            false,
        ),
        (
            "files only: nested file matches",
            &files_only,
            "read",
            Some("src/lib.rs"),
            true,
        ),
        (
            "files only: root-level file matches **/*",
            &files_only,
            "read",
            Some("Cargo.toml"),
            true,
        ),
        (
            "files only: no file path does not match",
            &files_only,
            "read",
            None,
            false,
        ),
        (
            "tools only: tool matches without path",
            &tools_only,
            "edit",
            None,
            true,
        ),
        (
            "tools only: non-matching tool",
            &tools_only,
            "read",
            Some("src/lib.rs"),
            false,
        ),
        (
            "no matchers: never matches",
            &no_matchers,
            "edit",
            Some("src/lib.rs"),
            false,
        ),
    ];

    for (label, skill, tool_name, file_path, expected) in cases {
        assert_eq!(
            skill.matches_tool_call(tool_name, file_path),
            expected,
            "case `{label}`"
        );
    }
}

#[test]
fn parse_skill_content_supports_yaml_block_scalars_and_sequences() {
    let path = Path::new("/skills/yaml/SKILL.md");
    let (skill, body) = parse_skill_content(
        path,
        indoc! {"
            ---
            name: yaml-skill
            description: >-
              Check Rust changes for idioms, error handling,
              and test coverage.
            on-files:
              - '*.rs'
              - Cargo.toml
            on-tools:
              - edit
              - write
            ---

            # YAML Skill
        "},
    )
    .expect("parse yaml frontmatter");

    assert_eq!(
        skill.description,
        "Check Rust changes for idioms, error handling, and test coverage."
    );
    assert_eq!(skill.on_files, vec!["*.rs", "Cargo.toml"]);
    assert_eq!(skill.on_tools, vec!["edit", "write"]);
    assert_eq!(body, "# YAML Skill\n");
}

#[test]
fn parse_skill_content_validates_required_fields_and_maps_errors() {
    let path = Path::new("/skills/demo/SKILL.md");

    assert!(matches!(
        parse_skill_content(path, "no frontmatter"),
        Err(SkillError::MissingFrontmatter { .. })
    ));

    assert!(matches!(
        parse_skill_content(
            path,
            indoc! {"
                ---
                name: demo
            "}
        ),
        Err(SkillError::MalformedFrontmatter { .. })
    ));

    assert!(matches!(
        parse_skill_content(
            path,
            indoc! {"
                ---
                description: only desc
                ---
            "}
        ),
        Err(SkillError::MissingField { field: "name", .. })
    ));

    assert!(matches!(
        parse_skill_content(
            path,
            indoc! {"
                ---
                name: only-name
                ---
            "}
        ),
        Err(SkillError::MissingField {
            field: "description",
            ..
        })
    ));

    assert!(matches!(
        parse_skill_content(
            path,
            indoc! {"
                ---
                name: bad-activation
                description: Invalid activation mode
                activation: never
                ---
            "}
        ),
        Err(SkillError::MalformedFrontmatter { reason, .. })
            if reason.contains("invalid activation") && reason.contains("`on-demand`")
    ));

    assert!(matches!(
        parse_skill_content(
            path,
            indoc! {"
                ---
                name: bad-invocable
                description: Invalid user-invocable flag
                user-invocable: maybe
                ---
            "}
        ),
        Err(SkillError::MalformedFrontmatter { reason, .. })
            if reason.contains("invalid user-invocable")
    ));

    assert!(matches!(
        parse_skill_content(
            path,
            indoc! {"
                ---
                name: bad-on-match
                description: Invalid on-match combinator
                on-match: both
                ---
            "}
        ),
        Err(SkillError::MalformedFrontmatter { reason, .. })
            if reason.contains("invalid on-match") && reason.contains("`all`")
    ));
}

#[test]
fn parse_skill_content_rejects_non_scalar_values_for_scalar_fields() {
    let path = Path::new("/tmp/skills/bad/SKILL.md");
    let non_scalar_cases = [
        (
            "sequence user-invocable",
            indoc! {"
                ---
                name: list-invocable
                description: Non-scalar user-invocable
                user-invocable: [false]
                ---
            "},
            "user-invocable",
        ),
        (
            "sequence activation",
            indoc! {"
                ---
                name: list-activation
                description: Non-scalar activation
                activation: [always]
                ---
            "},
            "activation",
        ),
        (
            "sequence on-match",
            indoc! {"
                ---
                name: list-on-match
                description: Non-scalar on-match
                on-match: [any]
                ---
            "},
            "on-match",
        ),
    ];

    for (label, doc, expected_key) in non_scalar_cases {
        assert!(
            matches!(
                parse_skill_content(path, doc),
                Err(SkillError::MalformedFrontmatter { reason, .. })
                    if reason.contains(expected_key) && reason.contains("scalar")
            ),
            "case `{label}`"
        );
    }

    let empty_setting_cases = [
        (
            "null user-invocable",
            indoc! {"
                ---
                name: null-invocable
                description: Null user-invocable
                user-invocable: null
                ---
            "},
            "invalid user-invocable",
        ),
        (
            "empty activation",
            indoc! {r#"
                ---
                name: empty-activation
                description: Empty activation
                activation: ""
                ---
            "#},
            "invalid activation",
        ),
        (
            "empty on-match",
            indoc! {r#"
                ---
                name: empty-on-match
                description: Empty on-match
                on-match: ""
                ---
            "#},
            "invalid on-match",
        ),
    ];

    for (label, doc, expected_reason) in empty_setting_cases {
        assert!(
            matches!(
                parse_skill_content(path, doc),
                Err(SkillError::MalformedFrontmatter { reason, .. })
                    if reason.contains(expected_reason)
            ),
            "case `{label}`"
        );
    }
}

#[test]
fn parse_skill_content_ignores_unknown_nested_metadata() {
    let path = Path::new("/tmp/skills/nested/SKILL.md");
    let (skill, body) = parse_skill_content(
        path,
        indoc! {"
            ---
            name: portable-skill
            description: Skill with nested third-party metadata
            metadata:
              author: team
              tags:
                - rust
                - security
            hooks:
              PreToolUse:
                - matcher: Bash
                  command: echo check
            ---

            Follow the checklist.
        "},
    )
    .expect("unknown nested metadata must be ignored");

    assert_eq!(skill.name, "portable-skill");
    assert_eq!(skill.description, "Skill with nested third-party metadata");
    assert_eq!(skill.activation, SkillActivation::OnDemand);
    assert!(skill.user_invocable);
    assert_eq!(body, "Follow the checklist.\n");
}

#[test]
fn format_skill_prompt_handles_empty_and_non_empty_args() {
    let cases = [
        (
            "empty args",
            "",
            indoc! {r#"
                <skill name="review">
                Check edge cases.
                </skill>"#
            },
        ),
        (
            "non-empty args",
            "focus on auth",
            indoc! {r#"
                <skill name="review">
                Check edge cases.
                </skill>

                focus on auth"#
            },
        ),
    ];

    for (label, args, expected) in cases {
        assert_eq!(
            format_skill_prompt("review", "\nCheck edge cases.\n", args),
            expected,
            "case `{label}`"
        );
    }
}

#[test]
fn default_roots_orders_project_before_global_and_deduplicates_home() {
    let cwd = Path::new("/repo");
    let roots = default_roots_from_env(
        cwd,
        Some(OsStr::new("/xdg")),
        Some(OsStr::new("/home/user")),
    );
    assert_eq!(
        roots,
        vec![
            PathBuf::from("/repo/.agents/skills"),
            PathBuf::from("/repo/.ox/skills"),
            PathBuf::from("/xdg/ox/skills"),
            PathBuf::from("/home/user/.config/ox/skills"),
            PathBuf::from("/home/user/.agents/skills"),
        ]
    );

    let deduped = default_roots_from_env(
        cwd,
        Some(OsStr::new("/home/user/.config")),
        Some(OsStr::new("/home/user")),
    );
    assert_eq!(
        deduped,
        vec![
            PathBuf::from("/repo/.agents/skills"),
            PathBuf::from("/repo/.ox/skills"),
            PathBuf::from("/home/user/.config/ox/skills"),
            PathBuf::from("/home/user/.agents/skills"),
        ]
    );
}

#[test]
fn discover_loads_home_agents_skills_with_ox_skills_precedence() {
    let temp = TempDir::new().expect("tempdir");
    let cwd = temp.path().join("repo");
    let xdg = temp.path().join("xdg");
    let home = temp.path().join("home");

    write_skill(
        &xdg.join("ox").join("skills"),
        "shared",
        indoc! {"
            ---
            name: shared
            description: From ox skills
            ---

            Ox body.
        "},
    );
    write_skill(
        &home.join(".agents").join("skills"),
        "shared",
        indoc! {"
            ---
            name: shared
            description: From home agents skills
            ---

            Agents body.
        "},
    );
    write_skill(
        &home.join(".agents").join("skills"),
        "agents-only",
        indoc! {"
            ---
            name: agents-only
            description: Only in home agents skills
            ---

            Agents-only body.
        "},
    );

    let roots = default_roots_from_env(&cwd, Some(xdg.as_os_str()), Some(home.as_os_str()));
    let registry = SkillRegistry::discover(&roots);

    assert_eq!(
        registry.get("shared").expect("shared").description,
        "From ox skills"
    );
    assert_eq!(
        registry
            .get("agents-only")
            .expect("agents-only")
            .description,
        "Only in home agents skills"
    );
}

#[test]
fn discover_orders_roots_with_project_precedence_and_skips_malformed() {
    let temp = TempDir::new().expect("tempdir");
    let local_root = temp.path().join("local");
    let global_root = temp.path().join("global");
    let missing_root = temp.path().join("missing");

    write_skill(
        &local_root,
        "deploy",
        indoc! {"
            ---
            name: deploy
            description: Local deploy override
            ---

            Local body.
        "},
    );

    write_skill(&local_root, "broken", "# No frontmatter here\n");

    write_skill(
        &global_root,
        "deploy",
        indoc! {"
            ---
            name: deploy
            description: Global deploy
            ---

            Global body.
        "},
    );

    write_skill(
        &global_root,
        "review",
        indoc! {r#"
            ---
            name: 'review'
            description: "Review code carefully"
            ---

            Review body.
        "#},
    );

    let registry = SkillRegistry::discover(&[missing_root, local_root, global_root]);
    assert_eq!(registry.len(), 2);
    assert!(!registry.is_empty());

    let names: Vec<&str> = registry.list().iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["deploy", "review"]);

    assert_eq!(
        registry.get("deploy").expect("deploy").description,
        "Local deploy override"
    );

    assert_eq!(
        registry.get("review").expect("review").description,
        "Review code carefully"
    );
}

#[test]
fn discover_with_diagnostics_isolates_malformed_and_dangling_symlinks_while_loading_siblings() {
    let temp = TempDir::new().expect("tempdir");
    let root = temp.path().join("skills");
    let missing_root = temp.path().join("missing-root");
    let dangling_root = temp.path().join("dangling-root");
    std::os::unix::fs::symlink(temp.path().join("nonexistent-target"), &dangling_root)
        .expect("create dangling root symlink");

    write_skill(
        &root,
        "valid",
        indoc! {"
            ---
            name: valid
            description: Valid skill
            ---

            Body.
        "},
    );
    write_skill(&root, "broken", "no frontmatter");
    std::os::unix::fs::symlink(
        temp.path().join("missing-skill-dir"),
        root.join("dangling-entry"),
    )
    .expect("create dangling entry symlink");

    let broken_skill_dir = root.join("broken-file");
    std::fs::create_dir_all(&broken_skill_dir).expect("create broken skill dir");
    let broken_skill_file = broken_skill_dir.join(SKILL_FILENAME);
    std::os::unix::fs::symlink(temp.path().join("missing-skill.md"), &broken_skill_file)
        .expect("create dangling SKILL.md symlink");

    let not_a_dir = temp.path().join("not-a-dir");
    std::fs::write(&not_a_dir, "plain file").expect("write plain file");

    let discovery = SkillRegistry::discover_with_diagnostics(&[
        missing_root,
        dangling_root,
        not_a_dir.clone(),
        root,
    ]);
    assert_eq!(discovery.registry.len(), 1);
    assert!(discovery.registry.get("valid").is_some());
    assert_eq!(discovery.diagnostics.len(), 5);
    assert!(
        discovery
            .diagnostics
            .iter()
            .any(|err| matches!(err, SkillError::ReadDir { path, .. } if path == &not_a_dir))
    );
    assert!(
        discovery
            .diagnostics
            .iter()
            .any(|err| matches!(err, SkillError::MissingFrontmatter { .. }))
    );
    assert!(
        discovery
            .diagnostics
            .iter()
            .any(|err| matches!(err, SkillError::Io { path, .. } if path == &broken_skill_file))
    );
}

#[test]
fn discover_with_diagnostics_skips_fifo_skill_without_blocking() {
    let temp = TempDir::new().expect("tempdir");
    let root = temp.path().join("skills");
    write_skill(
        &root,
        "valid",
        indoc! {"
            ---
            name: valid
            description: Regular skill
            ---

            Regular body.
        "},
    );

    let fifo_dir = root.join("fifo-skill");
    std::fs::create_dir_all(&fifo_dir).expect("create fifo skill dir");
    let fifo_skill = fifo_dir.join(SKILL_FILENAME);
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo_skill)
        .status()
        .expect("run mkfifo");
    assert!(status.success(), "mkfifo failed");

    let linked_fifo_dir = root.join("linked-fifo-skill");
    std::fs::create_dir_all(&linked_fifo_dir).expect("create linked fifo skill dir");
    let linked_fifo_skill = linked_fifo_dir.join(SKILL_FILENAME);
    std::os::unix::fs::symlink(&fifo_skill, &linked_fifo_skill).expect("symlink to fifo");

    let (tx, rx) = std::sync::mpsc::channel();
    let root_for_thread = root.clone();
    std::thread::spawn(move || {
        _ = tx.send(SkillRegistry::discover_with_diagnostics(&[root_for_thread]));
    });

    let discovery = rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("skill discovery must not block on FIFOs");

    assert_eq!(discovery.registry.len(), 1);
    assert!(discovery.registry.get("valid").is_some());
    assert!(
        discovery.diagnostics.iter().any(|err| matches!(
            err,
            SkillError::Io { path, source }
                if path == &fifo_skill && source.kind() == std::io::ErrorKind::InvalidInput
        )),
        "expected non-regular file diagnostic for direct FIFO: {:?}",
        discovery.diagnostics
    );
    assert!(
        discovery.diagnostics.iter().any(|err| matches!(
            err,
            SkillError::Io { path, source }
                if path == &linked_fifo_skill && source.kind() == std::io::ErrorKind::InvalidInput
        )),
        "expected non-regular file diagnostic for symlinked FIFO: {:?}",
        discovery.diagnostics
    );
}

#[test]
fn discover_deduplicates_symlinked_roots_preserving_first_seen_path() {
    let temp = TempDir::new().expect("tempdir");
    let real_root = temp.path().join("real-skills");
    let link_root = temp.path().join("linked-skills");

    write_skill(
        &real_root,
        "demo",
        indoc! {"
            ---
            name: demo
            description: Demo skill
            ---

            Body.
        "},
    );
    std::os::unix::fs::symlink(&real_root, &link_root).expect("symlink root");

    let registry = SkillRegistry::discover(&[link_root.clone(), real_root]);
    assert_eq!(registry.len(), 1);
    let skill = registry.get("demo").expect("demo skill");
    assert_eq!(skill.path, link_root.join("demo").join(SKILL_FILENAME));
}

#[test]
fn registry_filters_always_active_and_matching_skills_deterministically() {
    let temp = TempDir::new().expect("tempdir");

    write_skill(
        temp.path(),
        "always-b",
        indoc! {"
            ---
            name: always-b
            description: Always active B
            activation: always
            ---

            Always B body.
        "},
    );

    write_skill(
        temp.path(),
        "always-a",
        indoc! {"
            ---
            name: always-a
            description: Always active A
            activation: always
            ---

            Always A body.
        "},
    );

    write_skill(
        temp.path(),
        "rust-files",
        indoc! {"
            ---
            name: rust-files
            description: Triggered on Rust files
            on-files:
              - '*.rs'
              - Cargo.toml
            ---

            Rust body.
        "},
    );

    write_skill(
        temp.path(),
        "edit-guard",
        indoc! {"
            ---
            name: edit-guard
            description: Triggered on edit tools
            on-tools:
              - edit
              - write
            ---

            Edit body.
        "},
    );

    let registry = SkillRegistry::discover(&[temp.path().to_path_buf()]);
    let always: Vec<&str> = registry
        .always_active()
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(always, vec!["always-a", "always-b"]);

    let matched: Vec<&str> = registry
        .matching_skills("edit", Some("src/lib.rs"))
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(matched, vec!["edit-guard", "rust-files"]);

    let invocable: Vec<&str> = registry
        .user_invocable()
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(invocable, vec!["edit-guard", "rust-files"]);
}

#[test]
fn always_active_prompt_returns_none_without_always_skills_and_renders_deterministically() {
    let temp = TempDir::new().expect("tempdir");
    write_skill(
        temp.path(),
        "on-demand",
        indoc! {"
            ---
            name: on-demand
            description: Loaded on demand
            ---

            On demand body.
        "},
    );

    let on_demand_only = SkillRegistry::discover(&[temp.path().to_path_buf()]);
    assert_eq!(on_demand_only.always_active_prompt(), None);

    write_skill(
        temp.path(),
        "always-z",
        indoc! {"
            ---
            name: always-z
            description: Second alphabetically
            activation: always
            ---

            Always Z body.
        "},
    );
    write_skill(
        temp.path(),
        "always-a",
        indoc! {"
            ---
            name: always-a
            description: First alphabetically
            activation: always
            ---

            Always A body.
        "},
    );

    let registry = SkillRegistry::discover(&[temp.path().to_path_buf()]);
    assert_eq!(
        registry.always_active_prompt().as_deref(),
        Some(indoc! {r#"
            <skill name="always-a">
            Always A body.
            </skill>

            <skill name="always-z">
            Always Z body.
            </skill>"#
        })
    );
}

#[test]
fn prompt_index_excludes_always_skills_and_formats_on_demand_deterministically() {
    let empty = SkillRegistry::new();
    assert!(empty.is_empty());
    assert_eq!(empty.prompt_index(), None);

    let mut registry = SkillRegistry::new();
    assert!(registry.register(Skill {
        name: "always-only".into(),
        description: "Already injected at session start".into(),
        path: PathBuf::from("/always/SKILL.md"),
        activation: SkillActivation::Always,
        user_invocable: false,
        on_files: Vec::new(),
        on_tools: Vec::new(),
        on_match: SkillMatchMode::All,
    }));
    assert_eq!(registry.prompt_index(), None);

    assert!(registry.register(Skill {
        name: "zeta".into(),
        description: "Last alphabetically".into(),
        path: PathBuf::from("/z/SKILL.md"),
        activation: SkillActivation::OnDemand,
        user_invocable: true,
        on_files: Vec::new(),
        on_tools: Vec::new(),
        on_match: SkillMatchMode::All,
    }));

    assert!(registry.register(Skill {
        name: "alpha".into(),
        description: "First alphabetically".into(),
        path: PathBuf::from("/a/SKILL.md"),
        activation: SkillActivation::OnDemand,
        user_invocable: true,
        on_files: Vec::new(),
        on_tools: Vec::new(),
        on_match: SkillMatchMode::All,
    }));

    assert!(!registry.register(Skill {
        name: "alpha".into(),
        description: "Duplicate ignored".into(),
        path: PathBuf::from("/dup/SKILL.md"),
        activation: SkillActivation::OnDemand,
        user_invocable: true,
        on_files: Vec::new(),
        on_tools: Vec::new(),
        on_match: SkillMatchMode::All,
    }));

    let index = registry.prompt_index().expect("non-empty index");
    assert_eq!(
        index,
        indoc! {"
            Available skills (call `load_skill` with a skill name to read its full instructions):
            - alpha: First alphabetically
            - zeta: Last alphabetically
        "}
    );
}

#[test]
fn load_body_strips_frontmatter_and_reports_unknown_skill() {
    let temp = TempDir::new().expect("tempdir");
    write_skill(
        temp.path(),
        "rust",
        indoc! {"
            ---
            # Comment inside frontmatter
            name: rust
            description: Rust guidelines
            extra: ignored
            ---

            # Rust

            Follow clippy.
        "},
    );

    let registry = SkillRegistry::discover(&[temp.path().to_path_buf()]);
    let body = registry.load_body("rust").expect("load rust body");
    assert_eq!(
        body,
        indoc! {"
            # Rust

            Follow clippy.
        "}
    );

    let err = registry.load_body("missing").expect_err("unknown skill");
    assert!(matches!(err, SkillError::NotFound(name) if name == "missing"));
}

#[tokio::test]
async fn load_skill_tool_returns_body_and_handles_errors() {
    let temp = TempDir::new().expect("tempdir");
    write_skill(
        temp.path(),
        "testing",
        indoc! {"
            ---
            name: testing
            description: Test authoring rules
            ---

            Run cargo test.
        "},
    );

    let registry = Arc::new(SkillRegistry::discover(&[temp.path().to_path_buf()]));
    let tool = LoadSkillTool::new(registry);
    assert_eq!(tool.spec().name, LOAD_SKILL_TOOL_NAME);
    assert_eq!(tool.spec().display_arg.as_deref(), Some("name"));

    let ctx = ToolContext::new(temp.path());
    let output = tool
        .execute(&ctx, json!({ "name": "testing" }))
        .await
        .expect("load skill");
    assert!(!output.is_error);
    assert_eq!(output.content, "Run cargo test.\n");
    let display = output.display.expect("load_skill should set display");
    assert_eq!(
        display,
        json!({
            "summary": "testing",
            "preview": "1 line",
            "blocks": [{
                "type": "markdown",
                "content": "Run cargo test.",
            }],
        })
    );

    let unknown = tool
        .execute(&ctx, json!({ "name": "nope" }))
        .await
        .expect_err("unknown skill error");
    assert!(matches!(unknown, ToolError::PreconditionFailed(msg) if msg.contains("nope")));

    let invalid_cases = [
        ("blank name", json!({ "name": "   " })),
        ("missing field", json!({})),
        ("unknown field", json!({ "name": "rust", "extra": true })),
    ];
    for (label, args) in invalid_cases {
        let err = tool.execute(&ctx, args).await.expect_err(label);
        assert!(matches!(err, ToolError::InvalidArgs(_)), "case `{label}`");
    }
}

#[test]
fn discover_ignores_regular_files_in_skill_root() {
    let temp = TempDir::new().expect("tempdir");
    std::fs::write(temp.path().join(".DS_Store"), b"binary").expect("write .DS_Store");
    std::fs::write(temp.path().join("README.md"), "# Skills\n").expect("write README.md");
    write_skill(
        temp.path(),
        "rust",
        indoc! {"
            ---
            name: rust
            description: Rust guidelines
            ---

            Follow clippy.
        "},
    );

    let discovery = SkillRegistry::discover_with_diagnostics(&[temp.path().to_path_buf()]);

    let diagnostics = &discovery.diagnostics;
    assert!(
        diagnostics.is_empty(),
        "regular files in skill root should not emit diagnostics: {diagnostics:?}"
    );
    assert!(discovery.registry.get("rust").is_some());
}

fn write_skill(root: &Path, dir_name: &str, contents: &str) -> PathBuf {
    let skill_dir = root.join(dir_name);
    std::fs::create_dir_all(&skill_dir).expect("create skill dir");
    let path = skill_dir.join(SKILL_FILENAME);
    std::fs::write(&path, contents).expect("write SKILL.md");
    path
}
