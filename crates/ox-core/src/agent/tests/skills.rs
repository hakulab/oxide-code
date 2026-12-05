use std::sync::Arc;

use futures_util::StreamExt as _;
use serde_json::json;
use tempfile::tempdir;

use super::super::{Agent, AgentConfig, AgentEvent};
use crate::client::{ResponseEvent, StopReason, Wire};
use crate::message::Message;
use crate::test_support::ScriptedWire;
use crate::tools::{ToolContext, ToolRegistry};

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
            indoc::indoc! {"
                ---
                name: rust-files
                description: Rust file rules
                on_files: *.rs
                ---

                Follow clippy lints.
            "},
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

#[tokio::test]
async fn skills_inject_always_on_start_and_matchers_once_per_session() {
    let dir = tempdir().expect("create tempdir");
    std::fs::write(dir.path().join("lib.rs"), "pub fn demo() {}\n").expect("write lib.rs");

    let skills = write_test_skills(&dir.path().join("skills"));
    let mut registry = ToolRegistry::with_defaults();
    registry.register(Arc::new(crate::skills::LoadSkillTool::new(Arc::clone(
        &skills,
    ))));

    let wire = Arc::new(ScriptedWire::new(vec![
        Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "call_0".into(),
                name: "load_skill".into(),
                arguments: json!({ "name": "manual-first" }),
                thought_signature: None,
            }),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ]),
        Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "call_1".into(),
                name: "read".into(),
                arguments: json!({ "path": "lib.rs" }),
                thought_signature: None,
            }),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ]),
        Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "call_2".into(),
                name: "read".into(),
                arguments: json!({ "path": "lib.rs" }),
                thought_signature: None,
            }),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ]),
        Ok(vec![
            Ok(ResponseEvent::TextDelta("done".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
    ]));

    let mut config = AgentConfig::new("claude-sonnet-5-5");
    config.system = Some("Base system.".into());

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(registry),
        ToolContext::new(dir.path()),
        config,
    )
    .with_skills(skills);

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("check lib.rs")])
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
