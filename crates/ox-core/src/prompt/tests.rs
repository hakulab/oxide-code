use std::fs;

use indoc::{formatdoc, indoc};
use tempfile::TempDir;

use super::*;
use crate::test_support::TEST_MODEL;

#[test]
fn render_template_substitutes_known_placeholders_and_preserves_unknown_or_invalid() {
    let rendered = render_template(
        "cwd={{cwd}}, spaced={{  model  }}, unknown={{unknown}}, dotted={{ matrix.os }}, upper={{UPPER}}, unclosed={{x",
        &[("cwd", "/repo"), ("model", TEST_MODEL)],
    );

    assert_eq!(
        rendered,
        format!(
            "cwd=/repo, spaced={TEST_MODEL}, unknown={{{{unknown}}}}, dotted={{{{ matrix.os }}}}, upper={{{{UPPER}}}}, unclosed={{{{x"
        )
    );
}

#[test]
fn render_template_handles_escaping_and_non_recursive_values() {
    let rendered = render_template(
        r"escaped=\{{cwd}}, spaced=\{{ model }}, invalid_esc=\{{UPPER}}, nonrec={{default}}",
        &[("default", "keep {{cwd}} literal"), ("cwd", "/repo")],
    );

    assert_eq!(
        rendered,
        r"escaped={{cwd}}, spaced={{ model }}, invalid_esc=\{{UPPER}}, nonrec=keep {{cwd}} literal"
    );
}

#[test]
fn with_section_preserves_order_and_replaces_duplicates_in_place() {
    let builder = SystemPromptBuilder::new()
        .with_section("identity", "v1")
        .with_section("tools", "bash")
        .with_section("identity", "v2");

    assert_eq!(builder.sections().len(), 2);
    assert_eq!(builder.sections()[0], PromptSection::new("identity", "v2"));
    assert_eq!(builder.sections()[1], PromptSection::new("tools", "bash"));
    assert_eq!(
        builder.get_section("tools"),
        Some(&PromptSection::new("tools", "bash"))
    );
    assert_eq!(builder.get_section("missing"), None);
}

#[test]
fn apply_override_supports_replace_append_prepend_and_remove() {
    let mut builder = SystemPromptBuilder::new()
        .with_section("identity", "Base identity.")
        .with_section("tools", "Tool list.")
        .with_section("skills", "")
        .with_section("instructions", "Follow conventions.");

    assert!(builder.apply_override(
        "identity",
        SectionOverride::Replace("Custom identity.".into()),
    ));
    assert!(builder.apply_override("tools", SectionOverride::Append("Extra tool.".into())));
    assert!(builder.apply_override("skills", SectionOverride::Append("Added skill.".into())));
    assert!(builder.apply_override(
        "instructions",
        SectionOverride::Prepend("Priority rule.".into()),
    ));
    assert!(builder.apply_override("skills", SectionOverride::Remove));
    assert!(!builder.apply_override("unknown", SectionOverride::Remove));

    let expected = indoc! {"
        Custom identity.

        Tool list.

        Extra tool.

        Priority rule.

        Follow conventions."
    };

    assert_eq!(builder.render(), expected);
}

#[test]
fn apply_override_prepend_on_empty_and_blank_additions() {
    let mut builder = SystemPromptBuilder::new()
        .with_section("empty", "   ")
        .with_section("keep", "Original.");

    assert!(builder.apply_override("empty", SectionOverride::Prepend("Filled.".into())));
    assert!(builder.apply_override("keep", SectionOverride::Append("   ".into())));
    assert!(builder.apply_override("keep", SectionOverride::Prepend("\n".into())));

    assert_eq!(builder.get_section("empty").unwrap().content, "Filled.");
    assert_eq!(builder.get_section("keep").unwrap().content, "Original.");
}

#[test]
fn add_section_and_extend_sections_compose_with_dir_overrides() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("plugin_ctx.md"),
        "Overridden plugin context.\n",
    )
    .unwrap();

    let mut builder = SystemPromptBuilder::new().with_section("identity", "Base identity.");
    builder.add_section(PromptSection::new("plugin_ctx", "Initial plugin context."));
    builder.extend_sections([
        PromptSection::new("identity", "Replaced identity."),
        PromptSection::new("extra", "Extra section."),
    ]);

    assert_eq!(
        builder.sections(),
        &[
            PromptSection::new("identity", "Replaced identity."),
            PromptSection::new("plugin_ctx", "Initial plugin context."),
            PromptSection::new("extra", "Extra section."),
        ]
    );

    let outcome = builder.apply_overrides_from_dir_fault_isolated(dir.path(), &[]);
    assert_eq!(outcome.applied, 1);
    assert!(outcome.errors.is_empty());

    let expected = indoc! {"
        Replaced identity.

        Overridden plugin context.

        Extra section."
    };

    assert_eq!(builder.render(), expected);
}

#[test]
fn apply_overrides_from_dir_updates_existing_and_registers_unknown_sections() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("identity.md"), "Project identity.\n").unwrap();
    fs::write(dir.path().join("tools.md"), "   \n").unwrap();
    fs::write(
        dir.path().join("custom.md"),
        "Custom for {{cwd}} ({{model}}){{default}}.\n",
    )
    .unwrap();
    fs::write(dir.path().join("blank_unknown.md"), "  \n\t ").unwrap();
    fs::write(dir.path().join("notes.txt"), "Not markdown.").unwrap();
    fs::create_dir(dir.path().join("nested.md")).unwrap();

    let mut builder = SystemPromptBuilder::new()
        .with_section("identity", "Default identity.")
        .with_section("tools", "Default tools.")
        .with_section("instructions", "Default instructions.");

    let outcome = builder.apply_overrides_from_dir_fault_isolated(
        dir.path(),
        &[("cwd", "/repo"), ("model", TEST_MODEL)],
    );
    assert_eq!(outcome.applied, 3);
    assert!(outcome.errors.is_empty());
    assert_eq!(builder.get_section("blank_unknown"), None);
    assert_eq!(
        builder.get_section("custom"),
        Some(&PromptSection::new(
            "custom",
            format!("Custom for /repo ({TEST_MODEL}).\n")
        ))
    );

    let expected = formatdoc! {"
        Project identity.

        Default instructions.

        Custom for /repo ({TEST_MODEL})."
    };

    assert_eq!(builder.render(), expected);
}

#[test]
fn apply_overrides_from_dir_with_vars_renders_default_and_extra_vars() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("instructions.md"),
        indoc! {"
            {{default}}

            Workspace: {{cwd}}
            Model: {{model}}"
        },
    )
    .unwrap();

    let mut builder = SystemPromptBuilder::new().with_section("instructions", "Base rules.");
    let outcome = builder.apply_overrides_from_dir_fault_isolated(
        dir.path(),
        &[("cwd", "/work/app"), ("model", "ox-model")],
    );

    assert_eq!(outcome.applied, 1);
    assert!(outcome.errors.is_empty());
    assert_eq!(
        builder.render(),
        indoc! {"
            Base rules.

            Workspace: /work/app
            Model: ox-model"
        }
    );
}

#[test]
fn apply_overrides_from_dir_handles_missing_dir_and_read_errors() {
    let dir = TempDir::new().unwrap();
    let missing = dir.path().join("does-not-exist");

    let mut builder = SystemPromptBuilder::new().with_section("identity", "Default.");
    let missing_outcome = builder.apply_overrides_from_dir_fault_isolated(&missing, &[]);
    assert_eq!(missing_outcome.applied, 0);
    assert!(missing_outcome.errors.is_empty());

    let file_path = dir.path().join("not-a-dir");
    fs::write(&file_path, "x").unwrap();
    let dir_outcome = builder.apply_overrides_from_dir_fault_isolated(&file_path, &[]);
    assert_eq!(dir_outcome.applied, 0);
    assert!(matches!(
        dir_outcome.errors.as_slice(),
        [PromptError::ReadDir { .. }]
    ));

    let bad_dir = TempDir::new().unwrap();
    fs::write(bad_dir.path().join("identity.md"), [0xff, 0xfe]).unwrap();
    let file_outcome = builder.apply_overrides_from_dir_fault_isolated(bad_dir.path(), &[]);
    assert_eq!(file_outcome.applied, 0);
    assert!(matches!(
        file_outcome.errors.as_slice(),
        [PromptError::ReadFile { .. }]
    ));
}

#[test]
fn render_skips_blank_sections_and_trims_outer_whitespace() {
    let builder = SystemPromptBuilder::new()
        .with_section("identity", "\n  You are ox.  \n")
        .with_section("empty", "   \n\t  ")
        .with_section("instructions", "Be concise.\n");

    let expected = indoc! {"
        You are ox.

        Be concise."
    };

    assert_eq!(builder.render(), expected);
}

#[test]
fn load_instructions_orders_trims_skips_blank_or_missing_and_deduplicates_symlinks() {
    let dir = TempDir::new().unwrap();
    let first = dir.path().join("first.md");
    let second = dir.path().join("second.md");
    let blank = dir.path().join("blank.md");
    let missing = dir.path().join("missing.md");
    let link_to_first = dir.path().join("first-link.md");

    fs::write(&first, "\n  First rule.  \n").unwrap();
    fs::write(&second, "Second rule.\n").unwrap();
    fs::write(&blank, "   \n\t  ").unwrap();
    std::os::unix::fs::symlink(&first, &link_to_first).unwrap();

    let paths = vec![missing, first, blank, link_to_first, second];
    let loaded = load_instructions(&paths);
    assert!(loaded.errors.is_empty());
    assert_eq!(
        loaded.content.as_deref(),
        Some("First rule.\n\nSecond rule.")
    );

    let repeated = load_instructions(&paths);
    assert_eq!(repeated.content, loaded.content);
    assert!(repeated.errors.is_empty());

    let empty = load_instructions(&[dir.path().join("nope.md"), dir.path().join("blank.md")]);
    assert_eq!(empty.content, None);
    assert!(empty.errors.is_empty());
}

#[test]
fn load_instructions_isolates_invalid_utf8_and_loads_sibling_files() {
    let dir = TempDir::new().unwrap();
    let good_before = dir.path().join("before.md");
    let bad = dir.path().join("bad.md");
    let good_after = dir.path().join("after.md");

    fs::write(&good_before, "Before rules.\n").unwrap();
    fs::write(&bad, [0xff, 0xfe]).unwrap();
    fs::write(&good_after, "After rules.\n").unwrap();

    let loaded = load_instructions(&[good_before, bad.clone(), good_after]);
    assert_eq!(
        loaded.content.as_deref(),
        Some("Before rules.\n\nAfter rules.")
    );
    assert_eq!(loaded.loaded_paths.len(), 2);
    assert_eq!(loaded.errors.len(), 1);
    assert!(matches!(
        &loaded.errors[0],
        PromptError::ReadFile { path, .. } if path == &bad
    ));
}

#[test]
fn load_instructions_reports_dangling_symlink_and_fault_isolated_overrides_continue_past_bad_file()
{
    let dir = TempDir::new().unwrap();
    let dangling = dir.path().join("dangling-agents.md");
    std::os::unix::fs::symlink(dir.path().join("missing-target.md"), &dangling).unwrap();
    let good = dir.path().join("good-agents.md");
    fs::write(&good, "Good instructions.\n").unwrap();

    let loaded = load_instructions(&[dangling.clone(), good.clone()]);
    assert_eq!(loaded.content.as_deref(), Some("Good instructions."));
    assert_eq!(loaded.loaded_paths, vec![good]);
    assert_eq!(loaded.errors.len(), 1);
    assert!(matches!(
        &loaded.errors[0],
        PromptError::ReadFile { path, .. } if path == &dangling
    ));

    let overrides_dir = dir.path().join("prompts");
    fs::create_dir(&overrides_dir).unwrap();
    fs::write(overrides_dir.join("a_bad.md"), [0xff, 0xfe]).unwrap();
    fs::write(overrides_dir.join("b_good.md"), "Valid override.\n").unwrap();

    let mut builder = SystemPromptBuilder::new();
    let result = builder.apply_overrides_from_dir_fault_isolated(&overrides_dir, &[]);
    assert_eq!(result.applied, 1);
    assert_eq!(result.errors.len(), 1);
    assert!(matches!(&result.errors[0], PromptError::ReadFile { .. }));
    assert_eq!(builder.render(), "Valid override.");
}

#[test]
fn load_instructions_and_overrides_skip_fifo_without_blocking() {
    let dir = TempDir::new().unwrap();
    let fifo = dir.path().join("AGENTS.md");
    mkfifo(&fifo);
    let good = dir.path().join("good-agents.md");
    fs::write(&good, "Valid instructions.\n").unwrap();

    let overrides_dir = dir.path().join("prompts");
    fs::create_dir(&overrides_dir).unwrap();
    let fifo_override = overrides_dir.join("base.md");
    mkfifo(&fifo_override);
    fs::write(overrides_dir.join("skills.md"), "Valid override.\n").unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let fifo_for_thread = fifo.clone();
    let good_for_thread = good.clone();
    let overrides_for_thread = overrides_dir.clone();
    std::thread::spawn(move || {
        let loaded = load_instructions(&[fifo_for_thread, good_for_thread]);
        let mut builder = SystemPromptBuilder::new();
        let override_result =
            builder.apply_overrides_from_dir_fault_isolated(&overrides_for_thread, &[]);
        _ = tx.send((loaded, override_result, builder.render()));
    });

    let (loaded, override_result, rendered) = rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("FIFO reads must not block");

    assert_eq!(loaded.content.as_deref(), Some("Valid instructions."));
    assert_eq!(loaded.loaded_paths, vec![good]);
    assert_eq!(loaded.errors.len(), 1);
    assert!(matches!(
        &loaded.errors[0],
        PromptError::ReadFile { path, source }
            if path == &fifo && source.kind() == std::io::ErrorKind::InvalidInput
    ));
    assert_eq!(override_result.applied, 1);
    assert!(override_result.errors.is_empty());
    assert_eq!(rendered, "Valid override.");
}

#[test]
fn token_breakdown_classifies_sections_and_skips_blank_entries() {
    let builder = SystemPromptBuilder::new()
        .with_section("base", "abcd1234")
        .with_section("instructions", "你好")
        .with_section("skills", "abcdefghijkl")
        .with_section("mcp", "abcd")
        .with_section("tools", "abcdefgh")
        .with_section("mcp_github", "中文测试")
        .with_section("blank", "   \n\t  ");

    let breakdown = builder.token_breakdown();
    assert_eq!(breakdown.instructions_tokens, 4);
    assert_eq!(breakdown.skills_tokens, 3);
    assert_eq!(breakdown.mcp_index_tokens, 7);
    assert_eq!(breakdown.total_tokens, 14);
}

#[test]
fn filter_sections_applies_allowlist_and_denylist() {
    let base = || {
        SystemPromptBuilder::new()
            .with_section("instructions", "AGENTS")
            .with_section("skills", "SKILLS")
            .with_section("mcp", "MCP")
            .with_section("goal", "GOAL")
    };

    let mut allow_only = base();
    allow_only.filter_sections(Some(&["instructions".into(), "skills".into()]), &[]);
    assert_eq!(allow_only.render(), "AGENTS\n\nSKILLS");

    let mut deny_only = base();
    deny_only.filter_sections(None, &["instructions".into(), "mcp".into()]);
    assert_eq!(deny_only.render(), "SKILLS\n\nGOAL");

    let mut both = base();
    both.filter_sections(
        Some(&["instructions".into(), "skills".into(), "mcp".into()]),
        &["mcp".into()],
    );
    assert_eq!(both.render(), "AGENTS\n\nSKILLS");

    let mut empty_allow = base();
    empty_allow.filter_sections(Some(&[]), &[]);
    assert_eq!(empty_allow.render(), "");
}

#[test]
fn insert_section_after_replaces_in_place_inserts_after_target_or_prepends() {
    let mut builder = SystemPromptBuilder::new()
        .with_section("instructions", "AGENTS")
        .with_section("skills", "SKILLS");

    builder.insert_section_after("instructions", PromptSection::new("profile", "PROFILE"));
    assert_eq!(builder.render(), "AGENTS\n\nPROFILE\n\nSKILLS");

    builder.insert_section_after("instructions", PromptSection::new("profile", "UPDATED"));
    assert_eq!(builder.render(), "AGENTS\n\nUPDATED\n\nSKILLS");

    let mut without_instructions = SystemPromptBuilder::new().with_section("skills", "SKILLS");
    without_instructions
        .insert_section_after("instructions", PromptSection::new("profile", "PROFILE"));
    assert_eq!(without_instructions.render(), "PROFILE\n\nSKILLS");
}

#[test]
fn prompt_prefix_cache_invalidated_checks_history_system_and_tools() {
    let tool_a = crate::message::ToolSpec {
        name: "read".to_owned(),
        description: "Read file".to_owned(),
        input_schema: serde_json::json!({}),
        read_only: true,
        parallel_safe: true,
        deferred: false,
        backgroundable: false,
        subagent_only: false,
        display_arg: None,
    };
    let tool_b = crate::message::ToolSpec {
        name: "write".to_owned(),
        description: "Write file".to_owned(),
        input_schema: serde_json::json!({}),
        read_only: false,
        parallel_safe: false,
        deferred: false,
        backgroundable: false,
        subagent_only: false,
        display_arg: None,
    };

    assert!(!prompt_prefix_cache_invalidated(
        false,
        Some("old"),
        Some("new"),
        std::slice::from_ref(&tool_a),
        std::slice::from_ref(&tool_b),
    ));
    assert!(!prompt_prefix_cache_invalidated(
        true,
        Some("same"),
        Some("same"),
        std::slice::from_ref(&tool_a),
        std::slice::from_ref(&tool_a),
    ));
    assert!(prompt_prefix_cache_invalidated(
        true,
        Some("old"),
        Some("new"),
        std::slice::from_ref(&tool_a),
        std::slice::from_ref(&tool_a),
    ));
    assert!(prompt_prefix_cache_invalidated(
        true,
        Some("same"),
        Some("same"),
        std::slice::from_ref(&tool_a),
        &[tool_a.clone(), tool_b],
    ));
}

fn mkfifo(path: &std::path::Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("run mkfifo");
    assert!(status.success(), "mkfifo failed");
}
