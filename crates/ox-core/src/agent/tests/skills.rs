use std::sync::Arc;

use futures_util::StreamExt as _;
use indoc::indoc;
use serde_json::json;
use tempfile::tempdir;

use super::super::{AgentConfig, AgentEvent, RunOptions};
use super::stub_file_tools_registry;
use crate::client::{ResponseEvent, StopReason, Usage, Wire};
use crate::compaction::{CompactionTrigger, extract_active_skills_block};
use crate::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner};
use crate::message::Message;
use crate::plugin::{PluginManager, PluginManifest};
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
