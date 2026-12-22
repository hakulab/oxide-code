use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};

use indoc::{formatdoc, indoc};
use serde_json::{Value, json};
use tempfile::tempdir;

use super::{
    ATTACHMENT_TOKEN_ESTIMATE, CompactRequest, CompactionError, CompactionSummaryView,
    CompactionTrigger, MAX_PRESERVED_SKILLS_CHARS, MAX_PRESERVED_SUBAGENT_OUTPUTS,
    SUMMARY_CLOSE_TAG, SUMMARY_OPEN_TAG, attach_archive_pointer, collect_loaded_skill_names,
    compact_messages, estimate_message_tokens, estimate_text_tokens, extract_active_skills_block,
    extract_active_skills_block_excluding, extract_prior_summary, extract_subagent_outputs_block,
    find_cut_point, format_active_skills_block_with_budget, parse_compaction_summary,
    prune_deferred_tools, rewrite_archive_pointer_session, strip_envelope_blocks,
};
use crate::config::CompactionConfig;
use crate::message::{AttachmentSource, ContentBlock, Message, Role};
use crate::plugin::{PluginManager, PluginManifest, RpcError};
use crate::skills::{SkillRegistry, format_skill_block};
use crate::test_support::{ScriptedPlugin, ScriptedReply, StubTool, test_manifest};
use crate::tools::ToolRegistry;

#[test]
fn estimate_text_and_message_tokens_handle_cjk_scripts_mixed_text_and_blocks() {
    let text_cases = [
        ("empty", "", 0),
        ("short_ascii", "abc", 0),
        ("pure_ascii", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", 10),
        ("han", "你好世界", 4),
        ("kana", "こんにちはカタカナ", 9),
        ("hangul", "안녕하세요", 5),
        ("fullwidth", "ＡＢＣ１２３！", 7),
        ("cjk_ext_b_and_g", "\u{20000}\u{20001}\u{30000}", 3),
        ("mixed_ascii_and_cjk", "hello 世界! 1234", 5),
    ];

    for (label, text, expected) in text_cases {
        assert_eq!(estimate_text_tokens(text), expected, "case `{label}`");
    }

    let multi_block = Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Text {
                text: "你好".into(),
            },
            ContentBlock::Reasoning {
                text: "plan".into(),
                signature: None,
            },
            ContentBlock::RedactedReasoning {
                data: "data".into(),
            },
            ContentBlock::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: json!({ "q": "世界" }),
                thought_signature: None,
            },
            ContentBlock::ToolResult {
                call_id: "c1".into(),
                content: "結果1234".into(),
                is_error: false,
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
        estimate_message_tokens(&multi_block),
        6 + 24 / 4 + ATTACHMENT_TOKEN_ESTIMATE
    );
}

#[test]
fn find_cut_point_triggers_earlier_for_cjk_than_equal_char_ascii() {
    let cjk_chunk = "漢".repeat(30);
    let ascii_chunk = "a".repeat(30);

    let cjk_messages = vec![
        Message::user(&cjk_chunk),
        Message::assistant(&cjk_chunk),
        Message::user(&cjk_chunk),
        Message::assistant(&cjk_chunk),
        Message::user(&cjk_chunk),
        Message::assistant(&cjk_chunk),
    ];
    let ascii_messages = vec![
        Message::user(&ascii_chunk),
        Message::assistant(&ascii_chunk),
        Message::user(&ascii_chunk),
        Message::assistant(&ascii_chunk),
        Message::user(&ascii_chunk),
        Message::assistant(&ascii_chunk),
    ];

    assert_eq!(find_cut_point(&cjk_messages, 40), Some(4));
    assert_eq!(find_cut_point(&ascii_messages, 40), None);
    assert_eq!(find_cut_point(&cjk_messages, 25), Some(4));
    assert_eq!(find_cut_point(&ascii_messages, 25), Some(2));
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

    let prose = "Use `<archived-transcript>` for history and `<br />` for line breaks.";
    let wrapped = format!("<compaction-summary>{prose}</compaction-summary>");
    assert_eq!(
        parse_compaction_summary(&wrapped),
        Some(CompactionSummaryView {
            summary: prose.to_owned(),
            archived_session_id: None,
            archived_seq_range: None,
        })
    );

    let non_trailing = r#"Discussed `<archived-transcript session="s1" seq="0..=2" />` in prose."#;
    let wrapped_non_trailing = format!("<compaction-summary>{non_trailing}</compaction-summary>");
    assert_eq!(
        parse_compaction_summary(&wrapped_non_trailing),
        Some(CompactionSummaryView {
            summary: non_trailing.to_owned(),
            archived_session_id: None,
            archived_seq_range: None,
        })
    );

    assert_eq!(parse_compaction_summary("ordinary user message"), None);
    assert_eq!(
        parse_compaction_summary("<compaction-summary>unclosed"),
        None
    );
}

#[test]
fn extract_active_skills_skips_always_and_keeps_tagged_skills() {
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
                call_id: "s1".into(),
                content: indoc! {r#"
                    Always body.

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
fn active_skill_names_round_trip_through_escaped_tags() {
    let dir = tempdir().expect("create tempdir");
    let name = r#"a"b&c"#;
    write_skill(dir.path(), name, "Quoted name", "", "Check the output.");
    let registry = SkillRegistry::discover(&[dir.path().to_path_buf()]);
    let prompt = crate::skills::format_skill_prompt(name, "Check the output.", "");

    let block = extract_active_skills_block(&[Message::user(prompt)], None, &registry)
        .expect("reload skill with quoted name");

    assert!(block.contains(r#"<skill name="a&quot;b&amp;c">"#));
    assert!(block.contains("Check the output."));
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
    let prefix = vec![
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolCall {
                id: "s1".into(),
                name: "load_skill".into(),
                arguments: json!({ "name": "beta-huge" }),
                thought_signature: None,
            }],
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                call_id: "s1".into(),
                content: "loaded".into(),
                is_error: false,
            }],
        },
    ];

    let block = extract_active_skills_block(&prefix, Some(prior), &registry).expect("skills block");
    assert!(block.contains(r#"<skill name="alpha-small">"#));
    assert!(block.contains("Small body."));
    assert!(block.contains(r#"<skill name="beta-huge">"#));
    assert!(block.contains("\n[truncated]"));
    assert!(!block.contains(&huge_body));
}

#[test]
fn format_active_skills_block_emits_pointer_when_allocation_below_minimum() {
    let dir = tempdir().expect("create tempdir");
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
fn prune_deferred_tools_selects_most_recent_and_evicts_oversized() {
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(
        StubTool::new("srv__small")
            .with_description("small")
            .deferred(),
    ));
    registry.register(Arc::new(
        StubTool::new("srv__huge")
            .with_description("x".repeat(500))
            .deferred(),
    ));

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
    registry.register(Arc::new(
        StubTool::new("srv__older")
            .with_description("a".repeat(300))
            .deferred(),
    ));
    registry.register(Arc::new(
        StubTool::new("srv__newer")
            .with_description("b".repeat(300))
            .deferred(),
    ));
    registry.register(Arc::new(
        StubTool::new("srv__alpha")
            .with_description("c".repeat(300))
            .deferred(),
    ));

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
async fn compact_messages_wraps_bare_plugin_summary() {
    let dir = tempdir().expect("create tempdir");
    let skills = SkillRegistry::new();
    let (plugins, _) = capturing_compactor_plugin("## Goal\nPlain body").await;

    let cfg = CompactionConfig {
        keep_recent_tokens: 0,
        ..CompactionConfig::default()
    };
    let req = CompactRequest {
        model: "mock-model",
        cwd: dir.path(),
        trusted: false,
        config: &cfg,
        skills: &skills,
        pinned_skills: &[],
        plugins: Some(&plugins),
        trigger: CompactionTrigger::Manual,
        focus: None,
        hook_guidance: None,
    };

    let messages = vec![Message::user("first"), Message::user("second")];
    let (_, outcome) = compact_messages(&req, &messages, None)
        .await
        .expect("compaction with bare summary");

    assert_eq!(
        outcome.summary,
        formatdoc! {"
            {SUMMARY_OPEN_TAG}
            ## Goal
            Plain body
            {SUMMARY_CLOSE_TAG}"
        }
    );
}

#[tokio::test]
async fn compact_messages_unwraps_prior_envelope_and_rewraps_preserved_blocks() {
    let dir = tempdir().expect("create tempdir");
    let skills_dir = dir.path().join("skills");
    write_skill(&skills_dir, "rust-style", "Rust style", "", "Use indoc.");
    let skills = SkillRegistry::discover(&[skills_dir]);

    let (plugins, captured) = capturing_compactor_plugin(indoc! {"
        ## Goal
        Merged summary

        <modified-files>
        src/main.rs
        </modified-files>"
    })
    .await;

    let cfg = CompactionConfig {
        keep_recent_tokens: 0,
        prompt: Some("inline override".into()),
        prompt_file: Some(dir.path().join("custom.md")),
        ..CompactionConfig::default()
    };
    let req = CompactRequest {
        model: "mock-model",
        cwd: dir.path(),
        trusted: true,
        config: &cfg,
        skills: &skills,
        pinned_skills: &[],
        plugins: Some(&plugins),
        trigger: CompactionTrigger::Auto,
        focus: Some("keep errors"),
        hook_guidance: Some("preserve paths"),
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
        Use indoc.
        </skill>
        </active-skills>

        <subagent-outputs>
        <subagent profile="reviewer" task="Initial audit">
        Prior finding.
        </subagent>
        </subagent-outputs>

        <archived-transcript session="s1" seq="0..=2" command="ox sessions show s1 --full" />
        </compaction-summary>"#
    });
    let messages = vec![
        prior_msg,
        Message::assistant("checked src/main.rs"),
        Message::user("latest user turn"),
    ];

    let (next, outcome) = compact_messages(&req, &messages, extract_prior_summary(&messages))
        .await
        .expect("incremental compaction");
    assert_eq!(next.len(), 2);
    assert_eq!(outcome.before_messages, 3);
    assert_eq!(outcome.after_messages, 2);
    assert_eq!(
        outcome.summary,
        indoc! {r#"
            <compaction-summary>
            ## Goal
            Merged summary

            <modified-files>
            src/main.rs
            </modified-files>

            <active-skills>
            <skill name="rust-style">
            Use indoc.

            </skill>
            </active-skills>

            <subagent-outputs>
            <subagent profile="reviewer" task="Initial audit">
            Prior finding.
            </subagent>
            </subagent-outputs>
            </compaction-summary>"#
        }
    );

    let sent = captured
        .lock()
        .expect("lock captured params")
        .clone()
        .expect("plugin should have received compaction/compact");
    assert_incremental_rpc_params(&sent, dir.path());
}

fn assert_incremental_rpc_params(sent: &Value, cwd: &Path) {
    assert_eq!(sent["model"], "mock-model");
    assert_eq!(sent["trigger"], "auto");
    assert_eq!(sent["focus"], "keep errors");
    assert_eq!(sent["hook_guidance"], "preserve paths");
    assert_eq!(sent["cwd"], cwd.display().to_string());
    assert_eq!(sent["trusted"], true);
    assert_eq!(
        sent["prompt_file"],
        cwd.join("custom.md").display().to_string()
    );
    assert_eq!(sent["prompt_override"], "inline override");
    assert_eq!(
        sent["messages"].as_array().expect("messages array").len(),
        1
    );
    assert_eq!(
        sent["messages"][0]["content"][0]["text"],
        "checked src/main.rs"
    );
    assert_eq!(
        sent["previous_summary"],
        indoc! {"
            ## Goal
            Initial summary

            <modified-files>
            src/lib.rs
            </modified-files>"
        }
    );
    assert!(sent.get("active_skills").is_none());
    assert!(sent.get("subagent_outputs").is_none());
}

#[tokio::test]
async fn compact_messages_returns_errors_for_single_turn_unavailable_empty_and_plugin_rpc() {
    let dir = tempdir().expect("create tempdir");
    let cfg = CompactionConfig {
        keep_recent_tokens: 0,
        ..CompactionConfig::default()
    };
    let skills = SkillRegistry::new();

    let base_req = CompactRequest {
        model: "mock-model",
        cwd: dir.path(),
        trusted: false,
        config: &cfg,
        skills: &skills,
        pinned_skills: &[],
        plugins: None,
        trigger: CompactionTrigger::Manual,
        focus: None,
        hook_guidance: None,
    };

    let err = compact_messages(&base_req, &[Message::user("only one")], None).await;
    assert!(matches!(err, Err(CompactionError::NothingToCompact)));

    let two_turns = vec![Message::user("first"), Message::user("second")];
    let err = compact_messages(&base_req, &two_turns, None).await;
    assert!(matches!(err, Err(CompactionError::Unavailable)));

    let empty_plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            compaction: true,
            ..test_manifest("empty-compactor")
        })
        .on_request("compaction/compact", |_| {
            ScriptedReply::Result(json!({ "summary": "   \n\t  " }))
        })
        .connect()
        .await
        .expect("connect empty plugin"),
    );
    let empty_plugins = PluginManager::from_clients(vec![empty_plugin]);
    let empty_req = CompactRequest {
        plugins: Some(&empty_plugins),
        ..base_req
    };
    let err = compact_messages(&empty_req, &two_turns, None).await;
    assert!(matches!(err, Err(CompactionError::EmptySummary)));

    let envelope_only_prior = vec![
        Message::user(indoc! {r#"
            <compaction-summary>
            <active-skills>
            <skill name="rust">
            Use indoc.
            </skill>
            </active-skills>
            </compaction-summary>"#
        }),
        Message::user("next turn"),
    ];
    let err = compact_messages(
        &empty_req,
        &envelope_only_prior,
        extract_prior_summary(&envelope_only_prior),
    )
    .await;
    assert!(matches!(err, Err(CompactionError::NothingToCompact)));

    let err_plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            compaction: true,
            ..test_manifest("err-compactor")
        })
        .on_request("compaction/compact", |_| {
            ScriptedReply::Error(RpcError::internal_error("boom"))
        })
        .connect()
        .await
        .expect("connect failing plugin"),
    );
    let err_plugins = PluginManager::from_clients(vec![err_plugin]);
    let err_req = CompactRequest {
        plugins: Some(&err_plugins),
        ..base_req
    };
    let err = compact_messages(&err_req, &two_turns, None).await;
    assert!(matches!(err, Err(CompactionError::Plugin(_))));
}

#[test]
fn strip_envelope_blocks_handles_interleaved_prose_file_lists_and_unclosed_tags() {
    let cases = [
        (
            "interleaved_prose",
            indoc! {r#"
                ## Goal
                First section.

                <active-skills>
                <skill name="rust">
                Use indoc.
                </skill>
                </active-skills>

                ## Progress
                Discussed the `<archived-transcript>` tag.

                <subagent-outputs>
                <subagent task="Audit">
                Clean.
                </subagent>
                </subagent-outputs>

                <archived-transcript session="s1" seq="0..=4" command="ox sessions show s1 --full" />

                ## Remaining
                Final section."#
            },
            indoc! {"
                ## Goal
                First section.

                ## Progress
                Discussed the `<archived-transcript>` tag.

                ## Remaining
                Final section."
            },
        ),
        (
            "preserves_file_lists",
            indoc! {r#"
                ## Goal
                Ship it.

                <modified-files>
                src/lib.rs
                </modified-files>

                <read-files>
                Cargo.toml
                </read-files>

                <active-skills>
                <skill name="rust">
                Keep it clean.
                </skill>
                </active-skills>"#
            },
            indoc! {"
                ## Goal
                Ship it.

                <modified-files>
                src/lib.rs
                </modified-files>

                <read-files>
                Cargo.toml
                </read-files>"
            },
        ),
        (
            "unclosed_tag_left_intact",
            indoc! {"
                ## Goal
                Keep going.

                <active-skills>
                unclosed body"
            },
            indoc! {"
                ## Goal
                Keep going.

                <active-skills>
                unclosed body"
            },
        ),
    ];

    for (name, input, expected) in cases {
        let actual = strip_envelope_blocks(input);

        assert_eq!(actual, expected, "case `{name}`");
    }
}

#[test]
fn extract_active_skills_excludes_pinned_skills() {
    let dir = tempdir().expect("create tempdir");
    let skills_dir = dir.path().join("skills");
    write_skill(&skills_dir, "pinned", "Pinned skill", "", "Pinned body.");
    write_skill(&skills_dir, "other", "Other skill", "", "Other body.");

    let registry = SkillRegistry::discover(&[skills_dir]);
    let prefix = vec![
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::ToolCall {
                    id: "s1".into(),
                    name: "load_skill".into(),
                    arguments: json!({ "name": "pinned" }),
                    thought_signature: None,
                },
                ContentBlock::ToolCall {
                    id: "s2".into(),
                    name: "load_skill".into(),
                    arguments: json!({ "name": "other" }),
                    thought_signature: None,
                },
            ],
        },
        Message {
            role: Role::User,
            content: vec![
                ContentBlock::ToolResult {
                    call_id: "s1".into(),
                    content: "loaded".into(),
                    is_error: false,
                },
                ContentBlock::ToolResult {
                    call_id: "s2".into(),
                    content: "loaded".into(),
                    is_error: false,
                },
            ],
        },
    ];

    let pinned = vec!["pinned".to_owned()];
    let block = extract_active_skills_block_excluding(&prefix, None, &registry, &pinned)
        .expect("non-pinned skill preserved");
    assert!(block.contains(r#"<skill name="other">"#));
    assert!(!block.contains(r#"<skill name="pinned">"#));
}

#[test]
fn extract_subagent_outputs_merges_prior_filters_errors_caps_count_and_escapes_attrs() {
    let prior = indoc! {r#"
        ## Goal
        Prior work.

        <subagent-outputs>
        <subagent profile="old" task="Initial &quot;scan&quot;">
        Prior finding 1
        </subagent>
        <subagent task="Second check">
        Prior finding 2
        </subagent>
        </subagent-outputs>
    "#};

    let prefix = vec![
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::ToolCall {
                    id: "sub-err".into(),
                    name: "invoke_subagent".into(),
                    arguments: json!({ "prompt": "Failing task" }),
                    thought_signature: None,
                },
                ContentBlock::ToolCall {
                    id: "sub-empty".into(),
                    name: "invoke_subagent".into(),
                    arguments: json!({ "prompt": "Empty task" }),
                    thought_signature: None,
                },
                ContentBlock::ToolCall {
                    id: "sub-1".into(),
                    name: "invoke_subagent".into(),
                    arguments: json!({
                        "profile": "rev<1>",
                        "prompt": "Check \"auth\" & <tls>"
                    }),
                    thought_signature: None,
                },
                ContentBlock::ToolCall {
                    id: "sub-2".into(),
                    name: "invoke_subagent".into(),
                    arguments: json!({ "prompt": "Long output task" }),
                    thought_signature: None,
                },
            ],
        },
        Message {
            role: Role::User,
            content: vec![
                ContentBlock::ToolResult {
                    call_id: "sub-err".into(),
                    content: "failed".into(),
                    is_error: true,
                },
                ContentBlock::ToolResult {
                    call_id: "sub-empty".into(),
                    content: "   \n ".into(),
                    is_error: false,
                },
                ContentBlock::ToolResult {
                    call_id: "sub-1".into(),
                    content: "Auth findings".into(),
                    is_error: false,
                },
                ContentBlock::ToolResult {
                    call_id: "sub-2".into(),
                    content: "x".repeat(9_000),
                    is_error: false,
                },
            ],
        },
    ];

    let block = extract_subagent_outputs_block(&prefix, Some(prior)).expect("subagent outputs");
    assert_eq!(
        block.matches("<subagent ").count(),
        MAX_PRESERVED_SUBAGENT_OUTPUTS
    );
    assert!(
        !block.contains("Prior finding 1"),
        "oldest entry should be evicted"
    );
    assert!(block.contains("Prior finding 2"));
    assert!(block.contains(r#"profile="rev&lt;1&gt;""#));
    assert!(block.contains(r#"task="Check &quot;auth&quot; &amp; &lt;tls&gt;""#));
    assert!(block.contains("Auth findings"));
    assert!(block.contains("[truncated]"));
    assert!(!block.contains("Failing task"));
    assert!(!block.contains("Empty task"));
}

#[tokio::test]
async fn compact_messages_wraps_active_skills_and_subagent_outputs_in_host_envelope() {
    let dir = tempdir().expect("create tempdir");
    let skills_dir = dir.path().join("skills");
    write_skill(&skills_dir, "rust", "Rust guide", "", "Use indoc.");
    let skills = SkillRegistry::discover(&[skills_dir]);

    let (plugins, captured) = capturing_compactor_plugin("## Goal\nMinimal summary").await;
    let cfg = CompactionConfig {
        keep_recent_tokens: 0,
        compact_prompt_append: Some("  Keep architectural invariants.  ".into()),
        ..CompactionConfig::default()
    };
    let req = CompactRequest {
        model: "mock-model",
        cwd: dir.path(),
        trusted: false,
        config: &cfg,
        skills: &skills,
        pinned_skills: &[],
        plugins: Some(&plugins),
        trigger: CompactionTrigger::Manual,
        focus: None,
        hook_guidance: None,
    };

    let messages = vec![
        Message::user("start"),
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::ToolCall {
                    id: "sk1".into(),
                    name: "load_skill".into(),
                    arguments: json!({ "name": "rust" }),
                    thought_signature: None,
                },
                ContentBlock::ToolCall {
                    id: "sa1".into(),
                    name: "invoke_subagent".into(),
                    arguments: json!({ "profile": "reviewer", "prompt": "Audit diff" }),
                    thought_signature: None,
                },
            ],
        },
        Message {
            role: Role::User,
            content: vec![
                ContentBlock::ToolResult {
                    call_id: "sk1".into(),
                    content: "loaded".into(),
                    is_error: false,
                },
                ContentBlock::ToolResult {
                    call_id: "sa1".into(),
                    content: "All checks passed.".into(),
                    is_error: false,
                },
            ],
        },
        Message::user("next turn"),
    ];

    let (_, outcome) = compact_messages(&req, &messages, None)
        .await
        .expect("compaction wraps preserved blocks");
    assert_eq!(
        outcome.summary,
        indoc! {r#"
            <compaction-summary>
            ## Goal
            Minimal summary

            <active-skills>
            <skill name="rust">
            Use indoc.

            </skill>
            </active-skills>

            <subagent-outputs>
            <subagent profile="reviewer" task="Audit diff">
            All checks passed.
            </subagent>
            </subagent-outputs>
            </compaction-summary>"#
        }
    );

    let sent = captured
        .lock()
        .expect("lock captured params")
        .clone()
        .expect("captured params");
    assert_eq!(sent["prompt_append"], "Keep architectural invariants.");
    assert!(sent.get("active_skills").is_none());
    assert!(sent.get("subagent_outputs").is_none());
}

#[test]
fn extract_active_skills_block_excluding_trims_pinned_skill_names() {
    let dir = tempdir().expect("create tempdir");
    let skills_dir = dir.path().join("skills");
    write_skill(&skills_dir, "rust", "Rust guide", "", "Use indoc.");
    let skills = SkillRegistry::discover(&[skills_dir]);

    let prefix = vec![
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolCall {
                id: "sk1".into(),
                name: "load_skill".into(),
                arguments: json!({ "name": "rust" }),
                thought_signature: None,
            }],
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                call_id: "sk1".into(),
                content: "loaded".into(),
                is_error: false,
            }],
        },
    ];

    assert!(
        extract_active_skills_block_excluding(&prefix, None, &skills, &["  rust  ".to_owned()])
            .is_none()
    );
}

#[test]
fn extract_active_skills_excludes_failed_and_unpaired_load_skill_calls() {
    let dir = tempdir().expect("create tempdir");
    let skills_dir = dir.path().join("skills");
    write_skill(&skills_dir, "allowed", "Allowed skill", "", "Allowed body.");
    write_skill(&skills_dir, "blocked", "Blocked skill", "", "Blocked body.");
    write_skill(
        &skills_dir,
        "unpaired",
        "Unpaired skill",
        "",
        "Unpaired body.",
    );

    let registry = SkillRegistry::discover(&[skills_dir]);
    let prefix = vec![
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::ToolCall {
                    id: "call-blocked".into(),
                    name: "load_skill".into(),
                    arguments: json!({ "name": "blocked" }),
                    thought_signature: None,
                },
                ContentBlock::ToolCall {
                    id: "call-unpaired".into(),
                    name: "load_skill".into(),
                    arguments: json!({ "name": "unpaired" }),
                    thought_signature: None,
                },
                ContentBlock::ToolCall {
                    id: "call-allowed".into(),
                    name: "load_skill".into(),
                    arguments: json!({ "name": "  allowed  " }),
                    thought_signature: None,
                },
            ],
        },
        Message {
            role: Role::User,
            content: vec![
                ContentBlock::ToolResult {
                    call_id: "call-blocked".into(),
                    content: r#"permission denied for <skill name="blocked">"#.into(),
                    is_error: true,
                },
                ContentBlock::ToolResult {
                    call_id: "call-allowed".into(),
                    content: "loaded".into(),
                    is_error: false,
                },
            ],
        },
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolCall {
                id: "call-unpaired".into(),
                name: "read".into(),
                arguments: json!({ "path": "notes.txt" }),
                thought_signature: None,
            }],
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                call_id: "call-unpaired".into(),
                content: "Notes".into(),
                is_error: false,
            }],
        },
    ];

    let block = extract_active_skills_block(&prefix, None, &registry).expect("skills block");
    assert!(block.contains(r#"<skill name="allowed">"#));
    assert!(block.contains("Allowed body."));
    assert!(!block.contains("blocked"));
    assert!(!block.contains("Blocked body."));
    assert!(!block.contains("unpaired"));
    assert!(!block.contains("Unpaired body."));
}

#[test]
fn collect_loaded_skill_names_filters_boundaries_and_roles() {
    let cases: [(&str, Vec<Message>, &[&str]); 4] = [
        (
            "keeps_non_compacted_message_at_index_0",
            vec![Message::user(format_skill_block(
                "first-turn",
                "User-invoked body.",
            ))],
            &["first-turn"],
        ),
        (
            "skips_compaction_summary_at_index_0",
            vec![
                Message::user(indoc! {r#"
                    <compaction-summary>
                    ## Goal
                    Continue after compaction.

                    <active-skills>
                    <skill name="compacted-only">
                    Body from before compaction.
                    </skill>
                    </active-skills>
                    </compaction-summary>"#
                }),
                Message::user(format_skill_block(
                    "post-compact",
                    "Body loaded after compaction.",
                )),
            ],
            &["post-compact"],
        ),
        (
            "skips_formatted_peer_mail_message",
            vec![Message::user(indoc! {r#"
                [Message from alice]: Please check this skill:
                <skill name="peer-skill">
                Peer mail must never suppress skill injection.
                </skill>"#
            })],
            &[],
        ),
        (
            "skips_assistant_text",
            vec![Message::assistant(format_skill_block(
                "assistant-echo",
                "Assistant text must never suppress skill injection.",
            ))],
            &[],
        ),
    ];

    for (label, messages, expected) in cases {
        let expected_set: BTreeSet<String> = expected.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(
            collect_loaded_skill_names(&messages),
            expected_set,
            "case `{label}`"
        );
    }
}

#[test]
fn collect_loaded_skill_names_filters_tool_result_errors_and_numbered_output() {
    let messages = vec![
        Message::user(format_skill_block("valid-user", "User-invoked body.")),
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::ToolCall {
                    id: "call-err".into(),
                    name: "load_skill".into(),
                    arguments: json!({ "name": "failed-load" }),
                    thought_signature: None,
                },
                ContentBlock::ToolCall {
                    id: "call-ok".into(),
                    name: "read".into(),
                    arguments: json!({ "path": "lib.rs" }),
                    thought_signature: None,
                },
            ],
        },
        Message {
            role: Role::User,
            content: vec![
                ContentBlock::ToolResult {
                    call_id: "call-err".into(),
                    content: format_skill_block("failed-load", "Error output must be ignored."),
                    is_error: true,
                },
                ContentBlock::ToolResult {
                    call_id: "call-ok".into(),
                    content: indoc! {r#"
                        1: <skill name="numbered-line">
                        2: Body from read output.
                        3: </skill>

                        <skill name="real-injected">
                        Real auto-loaded skill body.
                        </skill>"#
                    }
                    .into(),
                    is_error: false,
                },
            ],
        },
    ];

    let expected = BTreeSet::from(["real-injected".to_owned(), "valid-user".to_owned()]);
    assert_eq!(collect_loaded_skill_names(&messages), expected);
}

#[test]
fn collect_loaded_skill_names_validates_skill_tag_syntax() {
    let crlf = indoc! {r#"
        <skill name="crlf">
        body
        </skill>
    "#}
    .replace('\n', "\r\n");

    let cases: [(&str, &str, &[&str]); 9] = [
        ("crlf_line_endings", &crlf, &["crlf"]),
        (
            "xml_escaped_attribute",
            indoc! {r#"
                <skill name="a&amp;b&quot;c">
                body
                </skill>"#
            },
            &[r#"a&b"c"#],
        ),
        ("same_line", r#"<skill name="same-line">body</skill>"#, &[]),
        (
            "inline_prose",
            indoc! {r#"
                Explain `<skill name="inline">`
                body
                </skill>"#
            },
            &[],
        ),
        (
            "extra_attributes",
            indoc! {r#"
                <skill name="extra" attr="x">
                body
                </skill>"#
            },
            &[],
        ),
        (
            "empty_name",
            indoc! {r#"
                <skill name="">
                body
                </skill>"#
            },
            &[],
        ),
        (
            "newline_in_name",
            indoc! {r#"
                <skill name="line1
                line2">
                body
                </skill>"#
            },
            &[],
        ),
        (
            "unclosed_before_valid_block",
            indoc! {r#"
                <skill name="unclosed">
                body
                <skill name="valid">
                ok
                </skill>"#
            },
            &["valid"],
        ),
        (
            "unclosed_before_inline_close",
            indoc! {r#"
                <skill name="unclosed">
                prose </skill> inline"#
            },
            &[],
        ),
    ];

    for (label, text, expected) in cases {
        let expected_set: BTreeSet<String> = expected.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(
            collect_loaded_skill_names(&[Message::user(text)]),
            expected_set,
            "case `{label}`"
        );
    }
}

#[test]
fn compaction_summary_detection_rejects_inline_prose_mentions() {
    let leading_prose = "Explain <compaction-summary>x</compaction-summary>";
    let trailing_prose = "<compaction-summary>x</compaction-summary> in detail";
    let surrounding_prose = "Please check <compaction-summary>x</compaction-summary> carefully.";

    for text in [leading_prose, trailing_prose, surrounding_prose] {
        assert_eq!(parse_compaction_summary(text), None);
        assert_eq!(extract_prior_summary(&[Message::user(text)]), None);
    }

    let multi_block = Message {
        role: Role::User,
        content: vec![
            ContentBlock::Text {
                text: "<compaction-summary>x</compaction-summary>".into(),
            },
            ContentBlock::Text {
                text: "extra user block".into(),
            },
        ],
    };
    assert_eq!(extract_prior_summary(&[multi_block]), None);
}

#[test]
fn rewrite_archive_pointer_session_preserves_prose_mentions_before_real_pointer() {
    let prose = indoc! {r#"
        <compaction-summary>
        ## Progress
        Discussed `<archived-transcript>` formatting and `<archived-transcript foo>bar` edge cases.
        Keep `<archived-transcript-example session="parent-1" />` and `<archived-transcript unfinished`.
        </compaction-summary>"#
    };
    let summary = attach_archive_pointer(prose, "parent-1", 0, 5);

    let rewritten = rewrite_archive_pointer_session(&summary, "parent-1", "fork-2");

    assert_eq!(rewritten, attach_archive_pointer(prose, "fork-2", 0, 5));
}

#[test]
fn rewrite_archive_pointer_session_only_rewrites_trailing_exact_session_attr() {
    let with_embedded_example = indoc! {r#"
        <compaction-summary>
        ## Progress
        Example pointer from docs:
        <archived-transcript session="parent-1" seq="0..=1" command="ox sessions show parent-1 --full" />
        More summary prose follows.
        </compaction-summary>"#
    };
    let with_trailing = attach_archive_pointer(with_embedded_example, "parent-1", 0, 9);
    let rewritten = rewrite_archive_pointer_session(&with_trailing, "parent-1", "fork-2");
    assert_eq!(
        rewritten,
        attach_archive_pointer(with_embedded_example, "fork-2", 0, 9),
        "only the trailing host-generated pointer should be rewritten"
    );

    assert_eq!(
        rewrite_archive_pointer_session(with_embedded_example, "parent-1", "fork-2"),
        with_embedded_example,
        "an embedded example pointer followed by prose must not be rewritten"
    );

    let data_session_only = indoc! {r#"
        <compaction-summary>
        ## Progress
        <archived-transcript data-session="parent-1" seq="0..=5" />
        </compaction-summary>"#
    };
    assert_eq!(
        rewrite_archive_pointer_session(data_session_only, "parent-1", "fork-2"),
        data_session_only,
        "data-session must not match session attribute"
    );

    let data_session_and_exact = indoc! {r#"
        <compaction-summary>
        ## Progress
        <archived-transcript data-session="parent-1" session="parent-1" command="ox sessions show parent-1 --full" />
        </compaction-summary>"#
    };
    let expected_exact = indoc! {r#"
        <compaction-summary>
        ## Progress
        <archived-transcript data-session="parent-1" session="fork-2" command="ox sessions show fork-2 --full" />
        </compaction-summary>"#
    };
    assert_eq!(
        rewrite_archive_pointer_session(data_session_and_exact, "parent-1", "fork-2"),
        expected_exact,
        "only the exact session and command attributes should be rewritten"
    );
}

#[test]
fn parse_compaction_summary_preserves_embedded_closing_tag_and_envelope_metadata() {
    let wrapped = indoc! {r#"
        <compaction-summary>
        ## Goal
        Fixed parser handling of literal `</compaction-summary>` markers in prose.

        ## Progress
        Still working on follow-ups.

        <active-skills>
        <skill name="rust">
        Follow Rust style.
        </skill>
        </active-skills>

        <archived-transcript session="session-42" seq="0..=9" command="ox sessions show session-42 --full" />
        </compaction-summary>"#
    };

    let parsed = parse_compaction_summary(wrapped).expect("parse wrapped summary");
    assert!(
        parsed
            .summary
            .contains("literal `</compaction-summary>` markers")
    );
    assert!(parsed.summary.contains("Still working on follow-ups."));
    assert!(parsed.summary.contains("<active-skills>"));
    assert_eq!(parsed.archived_session_id.as_deref(), Some("session-42"));
    assert_eq!(parsed.archived_seq_range, Some((0, 9)));

    let messages = [Message::user(wrapped)];
    let prior = extract_prior_summary(&messages).expect("extract prior summary");
    assert!(prior.contains("Still working on follow-ups."));
    assert!(prior.contains("<active-skills>"));
    assert!(prior.contains(r#"session="session-42""#));
}

fn write_skill(
    skills_root: &Path,
    name: &str,
    description: &str,
    extra_frontmatter: &str,
    body: &str,
) {
    let dir = skills_root.join(name);
    std::fs::create_dir_all(&dir).expect("create skill dir");
    let content = if extra_frontmatter.is_empty() {
        formatdoc! {"
            ---
            name: {name}
            description: {description}
            ---
            {body}
        "}
    } else {
        formatdoc! {"
            ---
            name: {name}
            description: {description}
            {extra_frontmatter}
            ---
            {body}
        "}
    };
    std::fs::write(dir.join("SKILL.md"), content).expect("write SKILL.md");
}

async fn capturing_compactor_plugin(
    summary: &'static str,
) -> (PluginManager, Arc<StdMutex<Option<Value>>>) {
    let captured = Arc::new(StdMutex::new(None));
    let captured_ref = Arc::clone(&captured);
    let compactor = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            compaction: true,
            ..test_manifest("compactor")
        })
        .on_request("compaction/compact", move |params| {
            *captured_ref.lock().expect("lock captured params") = Some(params);
            ScriptedReply::Result(json!({ "summary": summary }))
        })
        .connect()
        .await
        .expect("connect compactor plugin"),
    );
    (PluginManager::from_clients(vec![compactor]), captured)
}
