use std::sync::Arc;

use futures_util::StreamExt as _;
use serde_json::json;
use tempfile::tempdir;

use super::super::{AgentEvent, RunOptions};
use super::stub_file_tools_registry;
use crate::client::Wire;
use crate::message::Message;
use crate::test_support::{AgentTestBuilder, ScriptedWire, TEST_MODEL, text_turn, tool_call_turn};

#[tokio::test]
async fn skills_inject_always_on_start_and_matchers_once_per_session() {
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
    let system = requests[0].system.as_deref().expect("system prompt");
    assert!(system.contains("Base system."));
    assert!(system.contains(r#"<skill name="always-policy">"#));
    assert!(system.contains("Always verify outputs."));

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

fn write_test_skills(skills_root: &std::path::Path) -> Arc<crate::skills::SkillRegistry> {
    for (subdir, contents) in [
        (
            "always-policy",
            indoc::indoc! {"
                ---
                name: always-policy
                description: Always active session rules
                activation: always
                on_tools: read
                ---

                Always verify outputs.
            "},
        ),
        (
            "rust-files",
            indoc::indoc! {r#"
                ---
                name: rust-files
                description: Rust file rules
                on_files: "*.rs"
                ---

                Follow clippy lints.
            "#},
        ),
        (
            "read-tool",
            indoc::indoc! {"
                ---
                name: read-tool
                description: Read tool guidance
                on_tools: read
                ---

                Inspect context around matches.
            "},
        ),
        (
            "manual-first",
            indoc::indoc! {"
                ---
                name: manual-first
                description: Loaded explicitly before matcher runs
                on_tools: read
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
