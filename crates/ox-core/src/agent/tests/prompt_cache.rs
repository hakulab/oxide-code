use std::sync::Arc;

use futures_util::StreamExt as _;
use serde_json::{Value, json};
use tempfile::tempdir;

use super::super::{AgentConfig, AgentEvent, RunOptions};
use super::stub_file_tools_registry;
use crate::client::{Request, ResponseEvent, StopReason, Usage, Wire, anthropic, google, openai};
use crate::compaction::SUMMARY_OPEN_TAG;
use crate::message::Message;
use crate::plugin::{PluginManager, PluginManifest};
use crate::prompt::SystemPromptBuilder;
use crate::test_support::{
    AgentTestBuilder, ScriptedPlugin, ScriptedReply, ScriptedTurn, ScriptedWire, StubTool,
    TEST_MODEL, events_turn, test_manifest, text_turn, tool_call_turn,
};
use crate::tools::LOAD_TOOL_SCHEMAS_NAME;

#[derive(Debug)]
struct SerializedProviderRequest {
    provider: &'static str,
    system: String,
    tools: String,
    messages: Vec<String>,
}

fn serialize_for_all_providers(req: &Request) -> [SerializedProviderRequest; 3] {
    [
        parse_provider_request(
            "openai",
            &openai::serialize_request_json(req).expect("serialize openai request"),
            "instructions",
            "tools",
            "input",
        ),
        parse_provider_request(
            "anthropic",
            &anthropic::serialize_request_json(req).expect("serialize anthropic request"),
            "system",
            "tools",
            "messages",
        ),
        parse_provider_request(
            "google",
            &google::serialize_request_json(req).expect("serialize google request"),
            "systemInstruction",
            "tools",
            "contents",
        ),
    ]
}

fn parse_provider_request(
    provider: &'static str,
    raw_json: &str,
    system_key: &str,
    tools_key: &str,
    messages_key: &str,
) -> SerializedProviderRequest {
    let value: Value = serde_json::from_str(raw_json).expect("parse serialized wire JSON");
    let system = serde_json::to_string(&value[system_key]).expect("serialize system field");
    let tools = serde_json::to_string(&value[tools_key]).expect("serialize tools field");
    let messages = value[messages_key]
        .as_array()
        .expect("messages field should be an array")
        .iter()
        .map(|item| serde_json::to_string(item).expect("serialize message item"))
        .collect();

    SerializedProviderRequest {
        provider,
        system,
        tools,
        messages,
    }
}

fn assert_message_prefix_identical(
    prev: &SerializedProviderRequest,
    next: &SerializedProviderRequest,
    context: &str,
) {
    assert!(
        next.messages.len() > prev.messages.len(),
        "{} ({context}): expected message list to grow ({} -> {})",
        prev.provider,
        prev.messages.len(),
        next.messages.len(),
    );
    assert_eq!(
        &next.messages[..prev.messages.len()],
        prev.messages.as_slice(),
        "{} ({context}): message prefix drifted across turns",
        prev.provider,
    );
}

fn realistic_system_prompt() -> String {
    SystemPromptBuilder::new()
        .with_section("base", "You are a concise coding assistant.")
        .with_section("instructions", "Follow workspace AGENTS.md rules strictly.")
        .with_section(
            "skills",
            r#"<available-skills><skill name="rust">Use Result.</skill></available-skills>"#,
        )
        .with_section(
            "mcp",
            r#"<deferred-tools><tool name="mcp__echo" description="Echo text" /></deferred-tools>"#,
        )
        .render()
}

fn tools_with_deferred_echo() -> crate::tools::ToolRegistry {
    let mut registry = stub_file_tools_registry();
    registry.register(Arc::new(
        StubTool::new("mcp__echo")
            .with_description("Echo text back")
            .deferred(),
    ));
    registry
}

#[tokio::test]
async fn within_epoch_multi_turn_requests_keep_byte_stable_prefix_across_providers() {
    let dir = tempdir().expect("create tempdir");
    std::fs::write(dir.path().join("notes.txt"), "initial notes").expect("write fixture");

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.system = Some(realistic_system_prompt());

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("c1", "read", json!({ "path": "notes.txt" })),
        tool_call_turn(
            "c2",
            "write",
            json!({ "path": "out.txt", "content": "updated" }),
        ),
        text_turn("All done."),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools_with_deferred_echo())
        .config(cfg)
        .build();

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("Read notes and write out.txt")],
            RunOptions::default(),
        )
        .collect()
        .await;
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Done { .. }))
    );

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 3);

    let serialized: Vec<[SerializedProviderRequest; 3]> =
        requests.iter().map(serialize_for_all_providers).collect();
    for provider_idx in 0..3 {
        let t1 = &serialized[0][provider_idx];
        let t2 = &serialized[1][provider_idx];
        let t3 = &serialized[2][provider_idx];

        assert_eq!(t1.system, t2.system, "{} system turn 1->2", t1.provider);
        assert_eq!(t2.system, t3.system, "{} system turn 2->3", t1.provider);
        assert_eq!(t1.tools, t2.tools, "{} tools turn 1->2", t1.provider);
        assert_eq!(t2.tools, t3.tools, "{} tools turn 2->3", t1.provider);
        assert_message_prefix_identical(t1, t2, "turn 1->2");
        assert_message_prefix_identical(t2, t3, "turn 2->3");
    }
}

#[tokio::test]
async fn deferred_tool_activation_updates_tools_once_and_keeps_system_byte_stable() {
    let dir = tempdir().expect("create tempdir");

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.system = Some(realistic_system_prompt());

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "c1",
            LOAD_TOOL_SCHEMAS_NAME,
            json!({ "names": ["mcp__echo"] }),
        ),
        tool_call_turn("c2", "mcp__echo", json!({})),
        text_turn("Echo complete."),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools_with_deferred_echo())
        .config(cfg)
        .build();

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("Load and call mcp__echo")],
            RunOptions::default(),
        )
        .collect()
        .await;
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Done { .. }))
    );

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 3);

    let serialized: Vec<[SerializedProviderRequest; 3]> =
        requests.iter().map(serialize_for_all_providers).collect();
    for provider_idx in 0..3 {
        let t1 = &serialized[0][provider_idx];
        let t2 = &serialized[1][provider_idx];
        let t3 = &serialized[2][provider_idx];

        assert_eq!(t1.system, t2.system, "{} system turn 1->2", t1.provider);
        assert_eq!(t2.system, t3.system, "{} system turn 2->3", t1.provider);
        assert_ne!(
            t1.tools, t2.tools,
            "{} tools should change at turn 2 after load_tool_schemas",
            t1.provider
        );
        assert!(
            t2.tools.contains("mcp__echo"),
            "{} turn 2 tools should include activated deferred tool",
            t1.provider
        );
        assert_eq!(
            t2.tools, t3.tools,
            "{} tools should stabilize across turns 2->3",
            t1.provider
        );
    }
}

#[tokio::test]
async fn compaction_epoch_refreshes_system_and_stabilizes_new_epoch() {
    let dir = tempdir().expect("create tempdir");
    std::fs::write(dir.path().join("notes.txt"), "epoch 2 notes").expect("write fixture");

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.system = Some(realistic_system_prompt());
    cfg.context_window = Some(10_000);
    cfg.compaction.enabled = true;
    cfg.compaction.auto_compact_pct = 80;
    cfg.compaction.reserve_tokens = 1_000;
    cfg.compaction.keep_recent_tokens = 0;

    let plugins = compactor_plugin("## Goal\nEpoch 2 summary").await;
    let wire = Arc::new(ScriptedWire::from_turns([
        high_usage_write_turn("out.txt"),
        tool_call_turn("c2", "read", json!({ "path": "notes.txt" })),
        text_turn("Epoch 2 done."),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools_with_deferred_echo())
        .config(cfg)
        .build()
        .with_plugins(plugins)
        .with_system_refresher(Arc::new(|| Some("epoch-2 refreshed system prompt".into())));

    let events: Vec<AgentEvent> = agent
        .run(
            vec![
                Message::user("earlier turn"),
                Message::assistant("earlier reply"),
                Message::user("write out.txt then read notes.txt"),
            ],
            RunOptions::default(),
        )
        .collect()
        .await;
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Compacted { .. }))
    );

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 3);

    let serialized: Vec<[SerializedProviderRequest; 3]> =
        requests.iter().map(serialize_for_all_providers).collect();
    for provider_idx in 0..3 {
        let epoch1 = &serialized[0][provider_idx];
        let epoch2_t1 = &serialized[1][provider_idx];
        let epoch2_t2 = &serialized[2][provider_idx];

        assert_ne!(
            epoch1.system, epoch2_t1.system,
            "{} system should refresh across compaction epoch",
            epoch1.provider
        );
        assert!(
            epoch2_t1.system.contains("epoch-2 refreshed system prompt"),
            "{} epoch 2 system missing refreshed text",
            epoch1.provider
        );
        assert!(
            epoch2_t1.messages[0].contains(SUMMARY_OPEN_TAG)
                && epoch2_t1.messages[0].contains("Epoch 2 summary"),
            "{} epoch 2 should open with <compaction-summary>",
            epoch1.provider
        );

        assert_eq!(
            epoch2_t1.system, epoch2_t2.system,
            "{} epoch 2 system should be byte-stable",
            epoch1.provider
        );
        assert_eq!(
            epoch2_t1.tools, epoch2_t2.tools,
            "{} epoch 2 tools should be byte-stable",
            epoch1.provider
        );
        assert_message_prefix_identical(epoch2_t1, epoch2_t2, "epoch 2 turn 1->2");
    }
}

async fn compactor_plugin(summary: &'static str) -> Arc<PluginManager> {
    let compactor = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            compaction: true,
            ..test_manifest("compactor")
        })
        .on_request("compaction/compact", move |_| {
            ScriptedReply::Result(json!({ "summary": summary }))
        })
        .connect()
        .await
        .expect("connect compactor plugin"),
    );
    Arc::new(PluginManager::from_clients(vec![compactor]))
}

fn high_usage_write_turn(path: &str) -> ScriptedTurn {
    events_turn([
        ResponseEvent::ToolCall {
            id: "c1".into(),
            name: "write".into(),
            arguments: json!({ "path": path, "content": "hi\n" }),
            thought_signature: None,
        },
        ResponseEvent::Usage(Usage {
            input_tokens: 9_000,
            output_tokens: 400,
            reasoning_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        }),
        ResponseEvent::Done(StopReason::ToolUse),
    ])
}
