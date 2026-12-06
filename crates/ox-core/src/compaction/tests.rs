use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use indoc::{formatdoc, indoc};
use serde_json::{Value, json};
use tempfile::tempdir;

use super::{
    ATTACHMENT_TOKEN_ESTIMATE, CompactRequest, CompactionError, CompactionSummaryView,
    CompactionTrigger, MAX_COMPACTION_TOOL_OUTPUTS_CHARS, MAX_PRESERVED_SKILLS_CHARS,
    attach_archive_pointer, compact_messages, default_compaction_prompt, estimate_message_tokens,
    extract_active_skills_block, extract_files, find_cut_point,
    format_active_skills_block_with_budget, format_transcript, parse_compaction_summary,
    prune_deferred_tools, resolve_compaction_prompt, resolve_compaction_prompt_with_model,
};
use crate::client::{ResponseEvent, StopReason};
use crate::config::CompactionConfig;
use crate::message::{AttachmentSource, ContentBlock, Message, Role, ToolSpec};
use crate::skills::SkillRegistry;
use crate::test_support::ScriptedWire;
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};

fn write_skill(
    skills_root: &Path,
    name: &str,
    description: &str,
    extra_frontmatter: &str,
    body: &str,
) {
    let dir = skills_root.join(name);
    std::fs::create_dir_all(&dir).expect("create skill dir");
    let extra = if extra_frontmatter.is_empty() {
        String::new()
    } else {
        format!("{extra_frontmatter}\n")
    };
    let content = formatdoc! {"
        ---
        name: {name}
        description: {description}
        {extra}---
        {body}
    "};
    std::fs::write(dir.join("SKILL.md"), content).expect("write SKILL.md");
}

#[test]
fn resolve_compaction_prompt_follows_precedence() {
    let dir = tempdir().expect("create tempdir");
    let custom_file = dir.path().join("custom.md");
    std::fs::write(&custom_file, "from prompt_file").unwrap();

    let default_cfg = CompactionConfig::default();
    assert_eq!(
        resolve_compaction_prompt(dir.path(), &default_cfg, false).unwrap(),
        default_compaction_prompt(false)
    );
    assert_eq!(
        resolve_compaction_prompt(dir.path(), &default_cfg, true).unwrap(),
        default_compaction_prompt(true)
    );

    let inline_cfg = CompactionConfig {
        prompt: Some("inline prompt".into()),
        ..CompactionConfig::default()
    };
    assert_eq!(
        resolve_compaction_prompt(dir.path(), &inline_cfg, false).unwrap(),
        "inline prompt"
    );

    let file_cfg = CompactionConfig {
        prompt: Some("inline prompt".into()),
        prompt_file: Some(custom_file),
        ..CompactionConfig::default()
    };
    assert_eq!(
        resolve_compaction_prompt(dir.path(), &file_cfg, false).unwrap(),
        "from prompt_file"
    );

    let project_prompt = dir.path().join(".ox/prompts/compact.md");
    std::fs::create_dir_all(project_prompt.parent().unwrap()).unwrap();
    std::fs::write(&project_prompt, "from project").unwrap();
    assert_eq!(
        resolve_compaction_prompt(dir.path(), &file_cfg, false).unwrap(),
        "from project"
    );
}

#[test]
fn resolve_compaction_prompt_with_model_renders_placeholders() {
    let dir = tempdir().unwrap();
    let cfg = CompactionConfig {
        prompt: Some(
            indoc! {"
                {{default}}

                CWD={{cwd}} MODEL={{model}}"
            }
            .to_owned(),
        ),
        ..CompactionConfig::default()
    };

    let rendered =
        resolve_compaction_prompt_with_model(dir.path(), Some("gpt-test"), &cfg, false).unwrap();
    assert!(rendered.contains("compacting an ongoing coding agent conversation"));
    assert!(rendered.contains(&format!("CWD={}", dir.path().display())));
    assert!(rendered.contains("MODEL=gpt-test"));
}

#[test]
fn estimate_message_tokens_counts_chars_and_attachments() {
    let msg = Message {
        role: Role::User,
        content: vec![
            ContentBlock::Text {
                text: "a".repeat(40),
            },
            ContentBlock::Attachment {
                media_type: "image/png".into(),
                filename: Some("shot.png".into()),
                source: AttachmentSource::Base64 {
                    data: "AAAA".into(),
                },
            },
        ],
    };
    assert_eq!(
        estimate_message_tokens(&msg),
        10 + ATTACHMENT_TOKEN_ESTIMATE
    );
}

#[test]
fn find_cut_point_snaps_to_user_turn_and_never_splits_tool_pairs() {
    let messages = vec![
        Message::user("first user turn"),
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: json!({ "path": "a.rs" }),
                thought_signature: None,
            }],
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                call_id: "c1".into(),
                content: "x".repeat(400),
                is_error: false,
            }],
        },
        Message::assistant("done reading"),
        Message::user("second user turn"),
        Message::assistant("ok"),
    ];

    // With keep_recent_tokens = 0, snaps to the last human user turn (index 4).
    assert_eq!(find_cut_point(&messages, 0), Some(4));

    // With keep_recent_tokens = 200, index 4 has < 200 tokens, index 2 is ToolResult (not a user
    // turn), and index 0 is excluded (`i > 0`), so no cut point exists.
    assert_eq!(find_cut_point(&messages, 200), None);
}

#[test]
fn parse_compaction_summary_handles_plain_archived_and_non_summary_text() {
    let plain = indoc! {"
        <compaction-summary>
        ## Goal
        Ship compaction epochs.
        </compaction-summary>"
    };
    assert_eq!(
        parse_compaction_summary(plain),
        Some(CompactionSummaryView {
            summary: "## Goal\nShip compaction epochs.".to_owned(),
            archived_session_id: None,
            archived_seq_range: None,
        })
    );

    let with_pointer = attach_archive_pointer(plain, "session-42", 0, 7);
    assert!(with_pointer.contains("ox sessions show session-42 --full"));
    assert_eq!(
        parse_compaction_summary(&with_pointer),
        Some(CompactionSummaryView {
            summary: "## Goal\nShip compaction epochs.".to_owned(),
            archived_session_id: Some("session-42".to_owned()),
            archived_seq_range: Some((0, 7)),
        })
    );

    let special_id = r#"s&"1"<2>"#;
    let escaped = attach_archive_pointer(&format!("{plain}\n"), special_id, 0, 3);
    assert!(escaped.contains(r#"session="s&amp;&quot;1&quot;&lt;2&gt;""#));
    assert_eq!(
        parse_compaction_summary(&escaped),
        Some(CompactionSummaryView {
            summary: "## Goal\nShip compaction epochs.".to_owned(),
            archived_session_id: Some(special_id.to_owned()),
            archived_seq_range: Some((0, 3)),
        })
    );

    let dot_dot = indoc! {r#"
        <compaction-summary>
        Summary body

        <archived-transcript session="session-7" seq="1..4" command="ox sessions show session-7 --full" />
        </compaction-summary>"#
    };
    assert_eq!(
        parse_compaction_summary(dot_dot),
        Some(CompactionSummaryView {
            summary: "Summary body".to_owned(),
            archived_session_id: Some("session-7".to_owned()),
            archived_seq_range: Some((1, 4)),
        })
    );

    assert_eq!(parse_compaction_summary("ordinary user message"), None);
    assert_eq!(
        parse_compaction_summary("<compaction-summary>unclosed"),
        None
    );
}

#[test]
fn format_transcript_fairly_budgets_tool_outputs() {
    let small_output = "small tool output";
    let large_output = "y".repeat(MAX_COMPACTION_TOOL_OUTPUTS_CHARS + 1_000);
    let prefix = vec![Message {
        role: Role::User,
        content: vec![
            ContentBlock::ToolResult {
                call_id: "c1".into(),
                content: small_output.to_owned(),
                is_error: false,
            },
            ContentBlock::ToolResult {
                call_id: "c2".into(),
                content: large_output,
                is_error: false,
            },
        ],
    }];

    let transcript = format_transcript(&prefix, None, None);
    assert!(transcript.contains(small_output));
    assert!(transcript.contains("\n[truncated]"));
    assert!(transcript.chars().count() < MAX_COMPACTION_TOOL_OUTPUTS_CHARS + 512);
}

#[test]
fn extract_files_tracks_modified_read_and_prior_summary() {
    let prior = indoc! {"
        ## Goal
        Ship compaction.

        <modified-files>
        src/old_mod.rs
        </modified-files>

        <read-files>
        src/old_read.rs
        src/promoted.rs
        </read-files>
    "};
    let prefix = vec![Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::ToolCall {
                id: "1".into(),
                name: "read".into(),
                arguments: json!({ "path": "src/fresh_read.rs" }),
                thought_signature: None,
            },
            ContentBlock::ToolCall {
                id: "2".into(),
                name: "edit".into(),
                arguments: json!({ "path": "src/promoted.rs" }),
                thought_signature: None,
            },
        ],
    }];

    let files = extract_files(&prefix, Some(prior));
    assert_eq!(
        files.modified,
        BTreeSet::from(["src/old_mod.rs".into(), "src/promoted.rs".into()])
    );
    assert_eq!(
        files.read,
        BTreeSet::from(["src/fresh_read.rs".into(), "src/old_read.rs".into()])
    );
}

#[test]
fn extract_active_skills_skips_always_and_respects_budget() {
    let dir = tempdir().expect("create tempdir");
    let skills_dir = dir.path().join("skills");
    write_skill(
        &skills_dir,
        "always-one",
        "Always active",
        "activation: always",
        "Always body.",
    );
    write_skill(
        &skills_dir,
        "on-demand",
        "Loaded on demand",
        "",
        "On-demand body.",
    );

    let registry = SkillRegistry::discover(&[skills_dir]);
    let prefix = vec![
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolCall {
                id: "s1".into(),
                name: "load_skill".into(),
                arguments: json!({ "name": "always-one" }),
                thought_signature: None,
            }],
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                call_id: "s2".into(),
                content: indoc! {r#"
                    <skill name="on-demand">
                    On-demand body.
                    </skill>"#
                }
                .into(),
                is_error: false,
            }],
        },
    ];

    let block = extract_active_skills_block(&prefix, None, &registry).expect("skills block");
    assert!(block.contains(r#"<skill name="on-demand">"#));
    assert!(block.contains("On-demand body."));
    assert!(!block.contains("always-one"));
}

#[test]
fn extract_active_skills_truncates_oversized_skill_and_preserves_prior_skills() {
    let dir = tempdir().expect("create tempdir");
    let skills_dir = dir.path().join("skills");
    write_skill(
        &skills_dir,
        "alpha-small",
        "Small prior skill",
        "",
        "Small body.",
    );
    let huge_body = "x".repeat(MAX_PRESERVED_SKILLS_CHARS + 64);
    write_skill(&skills_dir, "beta-huge", "Oversized skill", "", &huge_body);

    let registry = SkillRegistry::discover(&[skills_dir]);
    let prior = indoc! {r#"
        ## Goal
        Continue work.

        <active-skills>
        <skill name="alpha-small">
        Small body.
        </skill>
        </active-skills>
    "#};
    let prefix = vec![Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolCall {
            id: "s1".into(),
            name: "load_skill".into(),
            arguments: json!({ "name": "beta-huge" }),
            thought_signature: None,
        }],
    }];

    let block = extract_active_skills_block(&prefix, Some(prior), &registry).expect("skills block");
    assert!(block.contains(r#"<skill name="alpha-small">"#));
    assert!(block.contains("Small body."));
    assert!(block.contains(r#"<skill name="beta-huge">"#));
    assert!(block.contains("\n[truncated]"));
    assert!(!block.contains(&huge_body));
}

#[test]
fn format_active_skills_block_emits_pointer_when_allocation_below_minimum() {
    let dir = tempdir().unwrap();
    let skills_root = dir.path().join("skills");
    let body = "z".repeat(256);
    write_skill(&skills_root, "big-skill", "Oversized skill", "", &body);

    let registry = SkillRegistry::discover(&[skills_root]);
    let names = BTreeSet::from(["big-skill".to_owned()]);
    let block =
        format_active_skills_block_with_budget(&names, &registry, 64).expect("skills block");

    assert!(block.contains(r#"<!-- omitted over budget: call load_skill("big-skill") -->"#));
    assert!(!block.contains(&body));
}

#[test]
fn prune_deferred_tools_applies_fair_budgeting_and_evicts_oversized() {
    struct SizedDeferredTool {
        name: &'static str,
        description: String,
    }

    #[async_trait]
    impl Tool for SizedDeferredTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.to_owned(),
                description: self.description.clone(),
                input_schema: json!({ "type": "object" }),
                deferred: true,
            }
        }

        async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::ok("ok"))
        }
    }

    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(SizedDeferredTool {
        name: "srv__small",
        description: "small".to_owned(),
    }));
    registry.register(Arc::new(SizedDeferredTool {
        name: "srv__huge",
        description: "x".repeat(500),
    }));

    let mut active = BTreeMap::new();
    active.insert("srv__small".to_owned(), 1);
    active.insert("srv__huge".to_owned(), 2);
    active.insert("srv__missing".to_owned(), 3);

    // Budget fits `srv__small` (~85 chars) but not `srv__huge` (~585 chars).
    let kept = prune_deferred_tools(&active, &registry, 250);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept.get("srv__small"), Some(&1));
    assert!(!kept.contains_key("srv__huge"));
    assert!(!kept.contains_key("srv__missing"));

    // Greedy recency selection: two large schemas competing for a budget that fits only one
    // preserves the more recently used tool instead of evicting both.
    registry.register(Arc::new(SizedDeferredTool {
        name: "srv__older",
        description: "a".repeat(300),
    }));
    registry.register(Arc::new(SizedDeferredTool {
        name: "srv__newer",
        description: "b".repeat(300),
    }));
    registry.register(Arc::new(SizedDeferredTool {
        name: "srv__alpha",
        description: "c".repeat(300),
    }));

    let mut recency_active = BTreeMap::new();
    recency_active.insert("srv__older".to_owned(), 1);
    recency_active.insert("srv__newer".to_owned(), 5);
    let kept_recent = prune_deferred_tools(&recency_active, &registry, 500);
    assert_eq!(kept_recent.len(), 1);
    assert_eq!(kept_recent.get("srv__newer"), Some(&5));

    // Equal `last_used_turn` breaks ties alphabetically (`srv__alpha` before `srv__newer`).
    let mut tie_active = BTreeMap::new();
    tie_active.insert("srv__newer".to_owned(), 5);
    tie_active.insert("srv__alpha".to_owned(), 5);
    let kept_tie = prune_deferred_tools(&tie_active, &registry, 500);
    assert_eq!(kept_tie.len(), 1);
    assert_eq!(kept_tie.get("srv__alpha"), Some(&5));
}

#[tokio::test]
async fn incremental_compaction_preserves_prior_files_and_active_skills() {
    let dir = tempdir().expect("create tempdir");
    let skills_dir = dir.path().join("skills");
    write_skill(
        &skills_dir,
        "rust-style",
        "Rust style guide",
        "",
        "Use indoc for multiline strings.",
    );
    let skills = SkillRegistry::discover(&[skills_dir]);

    let wire = ScriptedWire::new(vec![Ok(vec![
        Ok(ResponseEvent::TextDelta("## Goal\nMerged summary".into())),
        Ok(ResponseEvent::Done(StopReason::EndTurn)),
    ])]);

    let cfg = CompactionConfig {
        keep_recent_tokens: 0,
        ..CompactionConfig::default()
    };
    let req = CompactRequest {
        wire: &wire,
        model: "mock-model",
        cwd: dir.path(),
        config: &cfg,
        skills: &skills,
        plugins: None,
        trigger: CompactionTrigger::Auto,
        focus: None,
        hook_guidance: None,
    };

    let prior_msg = Message::user(indoc! {r#"
        <compaction-summary>
        ## Goal
        Initial summary

        <modified-files>
        src/lib.rs
        </modified-files>

        <active-skills>
        <skill name="rust-style">
        Use indoc for multiline strings.
        </skill>
        </active-skills>
        </compaction-summary>
    "#});
    let messages = vec![
        prior_msg,
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: json!({ "path": "src/main.rs" }),
                thought_signature: None,
            }],
        },
        Message::user("latest user turn"),
    ];

    let (next, outcome) = compact_messages(&req, &messages)
        .await
        .expect("incremental compaction");
    assert_eq!(next.len(), 2);
    assert_eq!(outcome.before_messages, 3);
    assert_eq!(outcome.after_messages, 2);
    assert!(outcome.summary.contains("Merged summary"));
    assert!(outcome.summary.contains("src/lib.rs"));
    assert!(outcome.summary.contains("src/main.rs"));
    assert!(outcome.summary.contains(r#"<skill name="rust-style">"#));
    assert!(outcome.summary.contains("Use indoc for multiline strings."));
}

#[tokio::test]
async fn compact_messages_returns_nothing_to_compact_on_single_turn() {
    let dir = tempdir().expect("create tempdir");
    let wire = ScriptedWire::new(Vec::new());
    let cfg = CompactionConfig {
        keep_recent_tokens: 0,
        ..CompactionConfig::default()
    };
    let skills = SkillRegistry::new();
    let req = CompactRequest {
        wire: &wire,
        model: "mock-model",
        cwd: dir.path(),
        config: &cfg,
        skills: &skills,
        plugins: None,
        trigger: CompactionTrigger::Manual,
        focus: None,
        hook_guidance: None,
    };

    let err = compact_messages(&req, &[Message::user("only one")]).await;
    assert!(matches!(err, Err(CompactionError::NothingToCompact)));
}
