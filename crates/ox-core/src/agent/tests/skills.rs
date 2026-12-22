use std::sync::{Arc, Mutex};

use futures_util::StreamExt as _;
use indoc::indoc;
use serde_json::json;
use tempfile::tempdir;

use super::super::{AgentConfig, AgentEvent, RunOptions};
use super::stub_file_tools_registry;
use crate::client::{ResponseEvent, StopReason, Usage, Wire};
use crate::compaction::{CompactionTrigger, extract_active_skills_block};
use crate::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner};
use crate::message::{ContentBlock, Message, Role};
use crate::plugin::{PluginManager, PluginManifest};
use crate::session::SessionStore;
use crate::skills::{LoadSkillTool, format_skill_block, format_skill_prompt};
use crate::test_support::{
    AgentTestBuilder, ScriptedPlugin, ScriptedReply, ScriptedWire, TEST_MODEL, events_turn,
    test_manifest, text_turn, tool_call_turn,
};

#[tokio::test]
async fn skills_premark_always_active_and_inject_matchers_once_per_session() {
    let dir = tempdir().expect("create tempdir");
    std::fs::write(dir.path().join("lib.rs"), "pub fn demo() {}\n").expect("write lib.rs");

    let skills = write_test_skills(&dir.path().join("skills"));
    let mut registry = stub_file_tools_registry();
    registry.register(Arc::new(crate::skills::LoadSkillTool::new(Arc::clone(
        &skills,
    ))));

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_0", "load_skill", json!({ "name": "manual-first" })),
        tool_call_turn("call_1", "read", json!({ "path": "lib.rs" })),
        tool_call_turn("call_2", "read", json!({ "path": "lib.rs" })),
        text_turn("done"),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(registry)
        .model(TEST_MODEL)
        .system("Base system.")
        .build()
        .with_skills(skills);

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("check lib.rs")], RunOptions::default())
        .collect()
        .await;

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 4);
    // Always-active skills flow through SystemPromptBuilder, so Agent leaves config.system
    // untouched while pre-marking them as loaded.
    assert_eq!(requests[0].system.as_deref(), Some("Base system."));

    let tool_results: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolResult { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_results.len(), 3);
    assert!(tool_results[0].contains("Manual guidance."));

    // First read injects matching skills not already loaded at session start or via load_skill.
    assert!(tool_results[1].contains(r#"<skill name="read-tool">"#));
    assert!(tool_results[1].contains("Inspect context around matches."));
    assert!(tool_results[1].contains(r#"<skill name="rust-files">"#));
    assert!(tool_results[1].contains("Follow clippy lints."));
    assert!(!tool_results[1].contains("always-policy"));
    assert!(!tool_results[1].contains("manual-first"));

    // Second read does not re-inject already loaded skills.
    assert!(!tool_results[2].contains("<skill name="));
}

#[tokio::test]
async fn compaction_preserves_the_skill_selected_by_a_pre_tool_hook() {
    let dir = tempdir().expect("create tempdir");
    let skills = write_test_skills(&dir.path().join("skills"));
    let mut registry = stub_file_tools_registry();
    registry.register(Arc::new(crate::skills::LoadSkillTool::new(Arc::clone(
        &skills,
    ))));
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("load", "load_skill", json!({ "name": "rust-files" })),
        text_turn("done"),
    ]));
    let updated = json!({ "hookSpecificOutput": { "updatedInput": { "name": "manual-first" } } });
    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(registry)
        .build()
        .with_skills(Arc::clone(&skills))
        .with_hooks(HookRunner::new(vec![HookConfig {
            event: HookEvent::PreToolUse,
            matchers: vec!["load_skill".into()],
            command: vec!["printf".into(), "%s".into(), updated.to_string()],
            timeout_ms: None,
            on_error: HookErrorPolicy::default(),
        }]));

    let events: Vec<_> = agent
        .run(vec![Message::user("load guidance")], RunOptions::default())
        .collect()
        .await;
    let Some(AgentEvent::Done { messages, .. }) = events.last() else {
        panic!("skill load failed: {events:?}");
    };
    let preserved = extract_active_skills_block(messages, None, &skills).expect("loaded skill");

    assert!(preserved.contains("Manual guidance."));
    assert!(!preserved.contains("Follow clippy lints."));
}

#[tokio::test]
async fn auto_compaction_keeps_always_skills_preloaded_and_resets_on_demand_matchers() {
    let dir = tempdir().expect("create tempdir");
    std::fs::write(dir.path().join("lib.rs"), "pub fn demo() {}\n").expect("write lib.rs");

    let skills = write_test_skills(&dir.path().join("skills"));
    let plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            compaction: true,
            ..test_manifest("compactor")
        })
        .on_request("compaction/compact", |_| {
            ScriptedReply::Result(json!({ "summary": "## Goal\nCompacted summary" }))
        })
        .connect()
        .await
        .expect("connect compactor plugin"),
    );
    let plugins = Arc::new(PluginManager::from_clients(vec![plugin]));

    let high_usage_read = events_turn([
        ResponseEvent::ToolCall {
            id: "call_1".into(),
            name: "read".into(),
            arguments: json!({ "path": "lib.rs" }),
            thought_signature: None,
        },
        ResponseEvent::Usage(Usage {
            input_tokens: 9_000,
            output_tokens: 500,
            reasoning_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        }),
        ResponseEvent::Done(StopReason::ToolUse),
    ]);
    let wire = Arc::new(ScriptedWire::from_turns([
        high_usage_read,
        tool_call_turn("call_2", "read", json!({ "path": "lib.rs" })),
        text_turn("done"),
    ]));

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.system = Some("initial-sys".into());
    cfg.context_window = Some(10_000);
    cfg.compaction.enabled = true;
    cfg.compaction.auto_compact_pct = 80;
    cfg.compaction.reserve_tokens = 1_000;
    cfg.compaction.keep_recent_tokens = 0;

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .config(cfg)
        .build()
        .with_skills(skills)
        .with_plugins(plugins)
        .with_system_refresher(Arc::new(|_| (Some("refreshed-sys".into()), None)));

    let events: Vec<AgentEvent> = agent
        .run(
            vec![
                Message::user("earlier turn"),
                Message::assistant("earlier reply"),
                Message::user("check lib.rs"),
            ],
            RunOptions::default(),
        )
        .collect()
        .await;

    assert!(events.iter().any(|ev| matches!(
        ev,
        AgentEvent::Compacted {
            trigger: CompactionTrigger::Auto,
            ..
        }
    )));

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].system.as_deref(), Some("initial-sys"));
    assert_eq!(requests[1].system.as_deref(), Some("refreshed-sys"));

    let tool_results: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolResult { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_results.len(), 2);

    assert!(tool_results[0].contains(r#"<skill name="read-tool">"#));
    assert!(tool_results[0].contains(r#"<skill name="rust-files">"#));
    assert!(!tool_results[0].contains("always-policy"));

    assert!(tool_results[1].contains(r#"<skill name="read-tool">"#));
    assert!(tool_results[1].contains(r#"<skill name="rust-files">"#));
    assert!(!tool_results[1].contains("always-policy"));
}

#[tokio::test]
async fn multi_turn_deduplicates_auto_loaded_skills_across_turns() {
    let dir = tempdir().expect("create tempdir");
    std::fs::write(dir.path().join("lib.rs"), "pub fn demo() {}\n").expect("write lib.rs");

    let skills = write_test_skills(&dir.path().join("skills"));
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_1", "read", json!({ "path": "lib.rs" })),
        text_turn("turn 1 done"),
        tool_call_turn("call_2", "read", json!({ "path": "lib.rs" })),
        text_turn("turn 2 done"),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .model(TEST_MODEL)
        .build()
        .with_skills(skills);

    let (turn1_results, mut history) =
        run_and_collect(&agent, vec![Message::user("check lib.rs")]).await;
    assert_eq!(turn1_results.len(), 1);
    assert!(turn1_results[0].contains(r#"<skill name="read-tool">"#));
    assert!(turn1_results[0].contains(r#"<skill name="rust-files">"#));

    history.push(Message::user("check lib.rs again"));
    let (turn2_results, _) = run_and_collect(&agent, history).await;
    assert_eq!(turn2_results.len(), 1);
    assert!(!turn2_results[0].contains("<skill name="));
}

#[tokio::test]
async fn explicit_load_skill_in_prior_turn_suppresses_auto_load_in_next_turn() {
    let dir = tempdir().expect("create tempdir");
    std::fs::write(dir.path().join("lib.rs"), "pub fn demo() {}\n").expect("write lib.rs");

    let skills = write_test_skills(&dir.path().join("skills"));
    let mut registry = stub_file_tools_registry();
    registry.register(Arc::new(LoadSkillTool::new(Arc::clone(&skills))));

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_1", "load_skill", json!({ "name": "manual-first" })),
        text_turn("loaded"),
        tool_call_turn("call_2", "read", json!({ "path": "lib.rs" })),
        text_turn("done"),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(registry)
        .model(TEST_MODEL)
        .build()
        .with_skills(skills);

    let (turn1_results, mut history) =
        run_and_collect(&agent, vec![Message::user("load manual-first")]).await;
    assert_eq!(turn1_results.len(), 1);
    assert!(turn1_results[0].contains(r#"<skill name="manual-first">"#));

    history.push(Message::user("now read lib.rs"));
    let (turn2_results, _) = run_and_collect(&agent, history).await;
    assert_eq!(turn2_results.len(), 1);
    assert!(turn2_results[0].contains(r#"<skill name="read-tool">"#));
    assert!(turn2_results[0].contains(r#"<skill name="rust-files">"#));
    assert!(!turn2_results[0].contains(r#"<skill name="manual-first">"#));
}

#[tokio::test]
async fn user_invoked_skill_prompt_suppresses_matching_auto_load_in_next_turn() {
    let dir = tempdir().expect("create tempdir");
    std::fs::write(dir.path().join("lib.rs"), "pub fn demo() {}\n").expect("write lib.rs");

    let skills = write_test_skills(&dir.path().join("skills"));
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("acknowledged"),
        tool_call_turn("call_1", "read", json!({ "path": "lib.rs" })),
        text_turn("done"),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(stub_file_tools_registry())
        .model(TEST_MODEL)
        .build()
        .with_skills(skills);

    let invoked = format_skill_prompt("rust-files", "Follow clippy lints.", "check lib.rs");
    let (_, mut history) = run_and_collect(&agent, vec![Message::user(invoked)]).await;

    history.push(Message::user("read lib.rs"));
    let (turn2_results, _) = run_and_collect(&agent, history).await;
    assert_eq!(turn2_results.len(), 1);
    assert!(turn2_results[0].contains(r#"<skill name="read-tool">"#));
    assert!(!turn2_results[0].contains(r#"<skill name="rust-files">"#));
}

#[tokio::test]
async fn resumed_session_deduplicates_skills_loaded_before_resume() {
    let dir = tempdir().expect("create tempdir");
    std::fs::write(dir.path().join("lib.rs"), "pub fn demo() {}\n").expect("write lib.rs");

    let skills = write_test_skills(&dir.path().join("skills"));
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory session store"),
    ));
    let session_id = "session-resume-skills";
    let working_dir = dir.path().display().to_string();
    store
        .lock()
        .expect("lock store")
        .create_session(session_id, "Resume skills", TEST_MODEL, &working_dir)
        .expect("create session");

    let wire1 = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_1", "read", json!({ "path": "lib.rs" })),
        text_turn("turn 1 done"),
    ]));
    let agent1 = AgentTestBuilder::new(dir.path())
        .wire(wire1)
        .tools(stub_file_tools_registry())
        .model(TEST_MODEL)
        .build()
        .with_skills(Arc::clone(&skills))
        .with_session(Arc::clone(&store), session_id);

    let (turn1_results, turn1_history) =
        run_and_collect(&agent1, vec![Message::user("check lib.rs")]).await;
    assert_eq!(turn1_results.len(), 1);
    assert!(turn1_results[0].contains(r#"<skill name="read-tool">"#));
    assert!(turn1_results[0].contains(r#"<skill name="rust-files">"#));

    {
        let store = store.lock().expect("lock store");
        for message in &turn1_history {
            store
                .append_message(session_id, message)
                .expect("persist turn 1 message");
        }
    }

    let mut resumed_messages = store
        .lock()
        .expect("lock store")
        .load_active_messages(session_id)
        .expect("load active messages");
    assert_eq!(resumed_messages.len(), turn1_history.len());
    resumed_messages.push(Message::user("check lib.rs after resume"));

    let wire2 = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_2", "read", json!({ "path": "lib.rs" })),
        text_turn("turn 2 done"),
    ]));
    let agent2 = AgentTestBuilder::new(dir.path())
        .wire(wire2)
        .tools(stub_file_tools_registry())
        .model(TEST_MODEL)
        .build()
        .with_skills(skills)
        .with_session(store, session_id);

    let (turn2_results, _) = run_and_collect(&agent2, resumed_messages).await;
    assert_eq!(turn2_results.len(), 1);
    assert!(!turn2_results[0].contains("<skill name="));
}

#[tokio::test]
async fn compaction_summary_boundary_allows_re_injection_then_deduplicates_again() {
    let dir = tempdir().expect("create tempdir");
    std::fs::write(dir.path().join("lib.rs"), "pub fn demo() {}\n").expect("write lib.rs");

    let skills = write_test_skills(&dir.path().join("skills"));
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_1", "read", json!({ "path": "lib.rs" })),
        text_turn("post-compact turn 1"),
        tool_call_turn("call_2", "read", json!({ "path": "lib.rs" })),
        text_turn("post-compact turn 2"),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(stub_file_tools_registry())
        .model(TEST_MODEL)
        .build()
        .with_skills(skills);

    let summary = Message::user(indoc! {r#"
        <compaction-summary>
        ## Goal
        Continue after compaction.

        <active-skills>
        <skill name="read-tool">
        Inspect context around matches.
        </skill>
        <skill name="rust-files">
        Follow clippy lints.
        </skill>
        </active-skills>
        </compaction-summary>"#
    });

    let (turn1_results, mut history) =
        run_and_collect(&agent, vec![summary, Message::user("check lib.rs")]).await;
    assert_eq!(turn1_results.len(), 1);
    assert!(turn1_results[0].contains(r#"<skill name="read-tool">"#));
    assert!(turn1_results[0].contains(r#"<skill name="rust-files">"#));

    history.push(Message::user("check lib.rs again"));
    let (turn2_results, _) = run_and_collect(&agent, history).await;
    assert_eq!(turn2_results.len(), 1);
    assert!(!turn2_results[0].contains("<skill name="));
}

#[tokio::test]
async fn pinned_skills_still_inject_into_system_prompt_when_skill_tag_is_in_history() {
    let dir = tempdir().expect("create tempdir");
    std::fs::write(dir.path().join("lib.rs"), "pub fn demo() {}\n").expect("write lib.rs");

    let skills = write_test_skills(&dir.path().join("skills"));
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_1", "read", json!({ "path": "lib.rs" })),
        text_turn("done"),
    ]));

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.system = Some("Base system.".into());
    cfg.pinned_skills = vec!["rust-files".into()];

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .config(cfg)
        .build()
        .with_skills(skills);

    let prior_history = vec![
        Message::user(format_skill_block("rust-files", "Follow clippy lints.")),
        Message::assistant("noted"),
        Message::user("check lib.rs"),
    ];
    let (results, _) = run_and_collect(&agent, prior_history).await;

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    let system = requests[0].system.as_deref().expect("system prompt");
    assert!(system.contains("Base system."));
    assert!(system.contains(r#"<skill name="rust-files">"#));
    assert!(system.contains("Follow clippy lints."));

    assert_eq!(results.len(), 1);
    assert!(results[0].contains(r#"<skill name="read-tool">"#));
    assert!(!results[0].contains(r#"<skill name="rust-files">"#));
}

#[tokio::test]
async fn assistant_text_and_line_numbered_read_output_do_not_suppress_skill_injection() {
    let dir = tempdir().expect("create tempdir");
    std::fs::write(dir.path().join("lib.rs"), "pub fn demo() {}\n").expect("write lib.rs");

    let skills = write_test_skills(&dir.path().join("skills"));
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_2", "read", json!({ "path": "lib.rs" })),
        text_turn("done"),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(stub_file_tools_registry())
        .model(TEST_MODEL)
        .build()
        .with_skills(skills);

    let prior_history = vec![
        Message::user("inspect fixture"),
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolCall {
                id: "call_1".into(),
                name: "read".into(),
                arguments: json!({ "path": "fixture.md" }),
                thought_signature: None,
            }],
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                call_id: "call_1".into(),
                content: indoc! {r#"
                    1: <skill name="rust-files">
                    2: Follow clippy lints.
                    3: </skill>"#
                }
                .into(),
                is_error: false,
            }],
        },
        Message::assistant(indoc! {r#"
            <skill name="read-tool">
            Inspect context around matches.
            </skill>"#
        }),
        Message::user("now read lib.rs"),
    ];

    let (results, _) = run_and_collect(&agent, prior_history).await;
    assert_eq!(results.len(), 1);
    assert!(results[0].contains(r#"<skill name="read-tool">"#));
    assert!(results[0].contains(r#"<skill name="rust-files">"#));
}

async fn run_and_collect(
    agent: &super::super::Agent,
    messages: Vec<Message>,
) -> (Vec<String>, Vec<Message>) {
    let events: Vec<AgentEvent> = agent.run(messages, RunOptions::default()).collect().await;
    let tool_results = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolResult { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect();
    let final_messages = match events.into_iter().last() {
        Some(AgentEvent::Done { messages, .. }) => messages,
        other => panic!("expected AgentEvent::Done, got {other:?}"),
    };
    (tool_results, final_messages)
}

fn write_test_skills(skills_root: &std::path::Path) -> Arc<crate::skills::SkillRegistry> {
    for (subdir, contents) in [
        (
            "always-policy",
            indoc! {"
                ---
                name: always-policy
                description: Always active session rules
                activation: always
                on-tools: read
                ---

                Always verify outputs.
            "},
        ),
        (
            "rust-files",
            indoc! {"
                ---
                name: rust-files
                description: Rust file rules
                on-files: '*.rs'
                ---

                Follow clippy lints.
            "},
        ),
        (
            "read-tool",
            indoc! {"
                ---
                name: read-tool
                description: Read tool guidance
                on-tools: read
                ---

                Inspect context around matches.
            "},
        ),
        (
            "manual-first",
            indoc! {"
                ---
                name: manual-first
                description: Loaded explicitly before matcher runs
                on-tools: read
                ---

                Manual guidance.
            "},
        ),
    ] {
        let skill_dir = skills_root.join(subdir);
        std::fs::create_dir_all(&skill_dir).expect("create skill dir");
        std::fs::write(skill_dir.join("SKILL.md"), contents).expect("write SKILL.md");
    }
    Arc::new(crate::skills::SkillRegistry::discover(&[
        skills_root.to_path_buf()
    ]))
}
