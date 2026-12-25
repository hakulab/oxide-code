use std::io::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures_util::{StreamExt as _, stream};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::Notify;

use super::super::{
    AgentConfig, AgentEvent, AgentStopReason, RunOptions, SessionMode, SteeringMessage,
    SteeringMode, SteeringOrigin, SteeringSender, steering_channel,
};
use super::stub_file_tools_registry;
use crate::attachments::{AttachmentResolver, attachment_from_bytes};
use crate::catalog::{CatalogModel, InputModality};
use crate::client::{
    ClientError, EventStream, ReasoningEffort, Request, ResponseEvent, StopReason, Usage, Wire,
};
use crate::config::{AttachmentPolicy, AttachmentsConfig};
use crate::hooks::{HookErrorPolicy, HookEvent, HookRunner, PermissionHookStage};
use crate::message::{AttachmentSource, ContentBlock, Message, MessageDisplay, Role, ToolSpec};
use crate::plugin::{PluginCapabilities, PluginHookSubscription, PluginManager, PluginManifest};
use crate::test_support::{
    AgentTestBuilder, ScriptedPlugin, ScriptedReply, ScriptedWire, TEST_MODEL, error_turn,
    events_turn, stream_events_turn, test_manifest, text_turn, tool_call_turn,
};
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolProgressSink, ToolRegistry};

#[tokio::test]
async fn single_turn_text_and_thinking() {
    let wire = Arc::new(ScriptedWire::from_turns([events_turn([
        ResponseEvent::ReasoningDelta {
            text: "plan".into(),
            signature: Some("sig-1".into()),
        },
        ResponseEvent::TextDelta("Hello ".into()),
        ResponseEvent::TextDelta("world".into()),
        ResponseEvent::Usage(Usage {
            input_tokens: 10,
            output_tokens: 5,
            reasoning_tokens: 2,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        }),
        ResponseEvent::Done(StopReason::EndTurn),
    ])]));

    let dir = tempdir().expect("create tempdir");
    let agent = AgentTestBuilder::new(dir.path()).wire(wire).build();

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("hi")], RunOptions::default())
        .collect()
        .await;

    assert_eq!(events[0], AgentEvent::ThinkingDelta("plan".into()));
    assert_eq!(events[1], AgentEvent::TextDelta("Hello ".into()));
    assert_eq!(events[2], AgentEvent::TextDelta("world".into()));
    assert_eq!(
        events[3],
        AgentEvent::TurnUsage(Usage {
            input_tokens: 10,
            output_tokens: 5,
            reasoning_tokens: 2,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        })
    );

    match &events[4] {
        AgentEvent::Done {
            reason,
            turns,
            messages,
        } => {
            assert_eq!(*reason, AgentStopReason::Completed(StopReason::EndTurn));
            assert_eq!(*turns, 1);
            assert_eq!(messages.len(), 2);
            assert_eq!(messages[1].role, Role::Assistant);
            assert_eq!(
                messages[1].content,
                vec![
                    ContentBlock::Reasoning {
                        text: "plan".into(),
                        signature: Some("sig-1".into()),
                    },
                    ContentBlock::Text {
                        text: "Hello world".into(),
                    },
                ]
            );
        }

        other => panic!("expected Done event, got {other:?}"),
    }
}

#[tokio::test]
async fn multi_turn_tool_call_roundtrip() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            ResponseEvent::ToolCall {
                id: "call_1".into(),
                name: "write".into(),
                arguments: json!({ "path": "note.txt", "content": "hello\n" }),
                thought_signature: Some("sig-call-1".into()),
            },
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("Wrote note.txt."),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .session_mode(SessionMode::Yolo)
        .build();

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("write a file")], RunOptions::default())
        .collect()
        .await;

    assert!(matches!(
        &events[0],
        AgentEvent::ToolCallStart { id, name, summary, .. }
            if id == "call_1" && name == "write" && summary.as_deref() == Some("note.txt")
    ));
    assert!(matches!(
        &events[1],
        AgentEvent::ToolResult { call_id, name, is_error, display, .. }
            if call_id == "call_1"
                && name == "write"
                && !is_error
                && display
                    .as_ref()
                    .and_then(|d| d.get("summary"))
                    .and_then(serde_json::Value::as_str)
                    == Some("note.txt")
    ));
    assert_eq!(events[2], AgentEvent::TextDelta("Wrote note.txt.".into()));

    match &events[3] {
        AgentEvent::Done {
            reason,
            turns,
            messages,
        } => {
            assert_eq!(*reason, AgentStopReason::Completed(StopReason::EndTurn));
            assert_eq!(*turns, 2);
            assert_eq!(messages.len(), 4);
            assert_eq!(messages[2].role, Role::User);
            assert!(matches!(
                &messages[2].content[0],
                ContentBlock::ToolResult { call_id, is_error, .. }
                    if call_id == "call_1" && !is_error
            ));
        }

        other => panic!("expected Done event, got {other:?}"),
    }

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].messages.len(), 1);
    assert_eq!(requests[1].messages.len(), 3);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("note.txt")).expect("read written file"),
        "hello\n"
    );
}

#[tokio::test]
async fn preserves_redacted_reasoning_thought_signature_and_effort() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            ResponseEvent::RedactedReasoning("opaque-blob".into()),
            ResponseEvent::ToolCall {
                id: "call_sig".into(),
                name: "write".into(),
                arguments: json!({ "path": "sig.txt", "content": "ok\n" }),
                thought_signature: Some("sig-call-1".into()),
            },
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("Done."),
    ]));

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.reasoning_effort = Some(ReasoningEffort::High);

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .config(cfg)
        .build();

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("go")], RunOptions::default())
        .collect()
        .await;
    assert!(matches!(
        events.last(),
        Some(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 2,
            ..
        })
    ));

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].reasoning_effort, Some(ReasoningEffort::High));
    assert_eq!(requests[1].reasoning_effort, Some(ReasoningEffort::High));
    assert_eq!(
        requests[1].messages[1].content,
        vec![
            ContentBlock::RedactedReasoning {
                data: "opaque-blob".into(),
            },
            ContentBlock::ToolCall {
                id: "call_sig".into(),
                name: "write".into(),
                arguments: json!({ "path": "sig.txt", "content": "ok\n" }),
                thought_signature: Some("sig-call-1".into()),
            },
        ]
    );
}

#[tokio::test]
async fn agent_resolves_attachments_via_plugin_before_wire_stream() {
    let manifest = PluginManifest {
        attachment_converters: vec!["application/pdf".into()],
        ..test_manifest("pdf-converter")
    };
    let plugin = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("attachment/convert", |_| {
                ScriptedReply::Result(serde_json::json!({
                    "blocks": [{ "type": "text", "text": "extracted pdf text" }],
                }))
            })
            .connect()
            .await
            .unwrap(),
    );
    let plugins = Arc::new(PluginManager::from_clients(vec![plugin]));
    let resolver = Arc::new(
        AttachmentResolver::new(AttachmentsConfig::default(), text_only_model())
            .with_plugins(plugins),
    );

    let wire = Arc::new(ScriptedWire::from_turns([text_turn("ok")]));
    let dir = tempdir().unwrap();
    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .model("text-only")
        .build()
        .with_attachment_resolver(resolver);

    let events: Vec<_> = agent
        .run(vec![pdf_user_message()], RunOptions::default())
        .collect()
        .await;

    assert!(matches!(events.last(), Some(AgentEvent::Done { .. })));
    let recorded = wire.recorded_requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].messages[0].content,
        vec![ContentBlock::Text {
            text: "extracted pdf text".into(),
        }]
    );
}

#[tokio::test]
async fn agent_attachment_policy_error_emits_error_without_calling_wire() {
    let resolver = Arc::new(AttachmentResolver::new(
        AttachmentsConfig {
            policy: AttachmentPolicy::Error,
            ..AttachmentsConfig::default()
        },
        text_only_model(),
    ));
    let wire = Arc::new(ScriptedWire::empty());
    let dir = tempdir().unwrap();
    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .model("text-only")
        .build()
        .with_attachment_resolver(resolver);

    let events: Vec<_> = agent
        .run(vec![pdf_user_message()], RunOptions::default())
        .collect()
        .await;

    assert!(matches!(
        events.as_slice(),
        [AgentEvent::Error(msg)] if msg.contains("application/pdf")
    ));
    assert_eq!(wire.recorded_requests().len(), 0);
}

#[tokio::test]
async fn uncataloged_model_decodes_text_attachments_and_passes_binary_through() {
    let wire = Arc::new(ScriptedWire::from_turns([text_turn("ok")]));
    let dir = tempdir().unwrap();
    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .model("custom-uncataloged")
        .build();
    assert!(agent.attachment_resolver().is_none());

    let plain = attachment_from_bytes(
        b"pasted log line 1\npasted log line 2",
        "text/plain",
        Some("pasted-1.txt".into()),
        1024,
    )
    .unwrap();
    let json_att = attachment_from_bytes(
        br#"{"k":1}"#,
        "application/json",
        Some("payload.json".into()),
        1024,
    )
    .unwrap();
    let xml_att =
        attachment_from_bytes(b"<ok/>", "application/xml", Some("doc.xml".into()), 1024).unwrap();
    let image = attachment_from_bytes(
        b"\x89PNG\r\n\x1a\nfake",
        "image/png",
        Some("shot.png".into()),
        1024,
    )
    .unwrap();

    let msg = Message::new(
        Role::User,
        vec![
            ContentBlock::Text {
                text: "see:".into(),
            },
            plain,
            json_att,
            xml_att,
            image.clone(),
        ],
    );

    let events: Vec<_> = agent.run(vec![msg], RunOptions::default()).collect().await;

    assert!(matches!(events.last(), Some(AgentEvent::Done { .. })));
    let recorded = wire.recorded_requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].messages[0].content,
        vec![
            ContentBlock::Text {
                text: "see:".into(),
            },
            ContentBlock::Text {
                text: "pasted log line 1\npasted log line 2".into(),
            },
            ContentBlock::Text {
                text: r#"{"k":1}"#.into(),
            },
            ContentBlock::Text {
                text: "<ok/>".into(),
            },
            image,
        ]
    );
}

#[tokio::test]
async fn agent_defers_tool_schemas_until_loaded_and_executes_tool() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "call_load",
            crate::tools::LOAD_TOOL_SCHEMAS_NAME,
            json!({ "names": ["mcp__echo"] }),
        ),
        tool_call_turn("call_echo", "mcp__echo", json!({ "msg": "hi" })),
        text_turn("All done."),
    ]));

    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(DeferredEchoTool { name: "mcp__echo" }));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(registry)
        .session_mode(SessionMode::Yolo)
        .build();

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("Use echo")], RunOptions::default())
        .collect()
        .await;

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 3);

    // Turn 1: deferred tool is omitted, `load_tool_schemas` is exposed.
    let turn1_tools: Vec<&str> = requests[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(turn1_tools, vec![crate::tools::LOAD_TOOL_SCHEMAS_NAME]);

    // Turn 2 & 3: `mcp__echo` schema is now active alongside `load_tool_schemas`.
    let turn2_tools: Vec<&str> = requests[1].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        turn2_tools,
        vec![crate::tools::LOAD_TOOL_SCHEMAS_NAME, "mcp__echo"]
    );

    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::ToolResult { name, content, is_error: false, .. }
            if name == "mcp__echo" && content == "echo:hi"
    )));
}

#[tokio::test]
async fn tool_error_is_returned_to_model_without_crashing() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_missing", "nonexistent", json!({})),
        text_turn("Recovered."),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(stub_file_tools_registry())
        .session_mode(SessionMode::Yolo)
        .build();

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("try unknown tool")],
            RunOptions::default(),
        )
        .collect()
        .await;

    assert!(matches!(
        &events[1],
        AgentEvent::ToolResult { call_id, is_error, content, .. }
            if call_id == "call_missing" && *is_error && content.contains("tool not found")
    ));
    assert_eq!(events[2], AgentEvent::TextDelta("Recovered.".into()));
    assert!(matches!(
        &events[3],
        AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 2,
            ..
        }
    ));
}

#[tokio::test]
async fn unlimited_max_turns_continues_past_32_turns() {
    let dir = tempdir().expect("create tempdir");
    let mut turns: Vec<_> = (1..=35)
        .map(|idx| tool_call_turn(format!("call_{idx}"), "nonexistent", json!({})))
        .collect();
    turns.push(text_turn("done"));
    let wire = Arc::new(ScriptedWire::from_turns(turns));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .build();
    assert_eq!(agent.config().max_turns, None);

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("loop")], RunOptions::default())
        .collect()
        .await;

    assert!(matches!(
        events.last(),
        Some(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 36,
            ..
        })
    ));
    assert_eq!(wire.recorded_requests().len(), 36);
}

#[tokio::test]
async fn stops_when_max_turns_reached() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_1", "nonexistent", json!({})),
        tool_call_turn("call_2", "nonexistent", json!({})),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .max_turns(2)
        .build();

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("loop")], RunOptions::default())
        .collect()
        .await;

    assert!(matches!(
        events.last(),
        Some(AgentEvent::Done {
            reason: AgentStopReason::MaxTurnsReached,
            turns: 2,
            ..
        })
    ));
    assert_eq!(wire.recorded_requests().len(), 2);
}

#[tokio::test]
async fn emits_error_on_wire_connect_failure() {
    let dir = tempdir().expect("create tempdir");
    let agent = AgentTestBuilder::new(dir.path())
        .turns([error_turn(ClientError::StreamParse(
            "connect failed".into(),
        ))])
        .build();

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("hi")], RunOptions::default())
        .collect()
        .await;

    assert_eq!(
        events,
        vec![AgentEvent::Error(
            "stream parse error: connect failed".into()
        )]
    );
}

#[tokio::test]
async fn emits_error_on_midstream_parse_failure() {
    let dir = tempdir().expect("create tempdir");
    let agent = AgentTestBuilder::new(dir.path())
        .turns([stream_events_turn([
            Ok(ResponseEvent::TextDelta("partial".into())),
            Err(ClientError::StreamParse("truncated".into())),
        ])])
        .build();

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("hi")], RunOptions::default())
        .collect()
        .await;

    assert_eq!(
        events,
        vec![
            AgentEvent::TextDelta("partial".into()),
            AgentEvent::Error("stream parse error: truncated".into()),
        ]
    );
}

#[tokio::test]
async fn empty_stream_completes_without_appending_empty_assistant_message() {
    let dir = tempdir().expect("create tempdir");
    let agent = AgentTestBuilder::new(dir.path())
        .turns([events_turn([])])
        .build();

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("hi")], RunOptions::default())
        .collect()
        .await;
    match &events[0] {
        AgentEvent::Done {
            reason,
            turns,
            messages,
        } => {
            assert_eq!(*reason, AgentStopReason::Completed(StopReason::EndTurn));
            assert_eq!(*turns, 1);
            assert_eq!(messages.len(), 1);
        }

        other => panic!("expected Done event, got {other:?}"),
    }
}

#[tokio::test]
async fn zero_max_turns_stops_immediately_without_calling_wire() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::empty());
    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .max_turns(0)
        .build();

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("hi")], RunOptions::default())
        .collect()
        .await;

    assert!(matches!(
        &events[0],
        AgentEvent::Done {
            reason: AgentStopReason::MaxTurnsReached,
            turns: 0,
            ..
        }
    ));
    assert_eq!(wire.recorded_requests(), []);
}

#[tokio::test]
async fn signature_only_reasoning_is_preserved_in_assistant_message() {
    let dir = tempdir().expect("create tempdir");
    let agent = AgentTestBuilder::new(dir.path())
        .turns([events_turn([
            ResponseEvent::ReasoningDelta {
                text: String::new(),
                signature: Some("sig-only".into()),
            },
            ResponseEvent::Done(StopReason::EndTurn),
        ])])
        .build();

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("hi")], RunOptions::default())
        .collect()
        .await;

    assert_eq!(events.len(), 1);
    match &events[0] {
        AgentEvent::Done { messages, .. } => {
            assert_eq!(
                messages[1].content,
                vec![ContentBlock::Reasoning {
                    text: String::new(),
                    signature: Some("sig-only".into()),
                }]
            );
        }

        other => panic!("expected Done event, got {other:?}"),
    }
}

fn text_only_model() -> CatalogModel {
    CatalogModel {
        id: "text-only".into(),
        ..crate::test_support::test_catalog_model(vec![InputModality::Text], None)
    }
}

fn pdf_user_message() -> Message {
    Message::new(
        Role::User,
        vec![ContentBlock::Attachment {
            media_type: "application/pdf".into(),
            filename: Some("report.pdf".into()),
            source: AttachmentSource::Base64 {
                data: "aGVsbG8=".into(),
            },
        }],
    )
}

struct DeferredEchoTool {
    name: &'static str,
}

#[async_trait]
impl crate::tools::Tool for DeferredEchoTool {
    fn spec(&self) -> crate::message::ToolSpec {
        crate::message::ToolSpec {
            name: self.name.to_owned(),
            description: "Deferred echo tool.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": { "msg": { "type": "string" } },
                "required": ["msg"]
            }),
            deferred: true,
            read_only: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        args: Value,
    ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
        let msg = args.get("msg").and_then(Value::as_str).unwrap_or("");
        Ok(crate::tools::ToolOutput::ok(format!("echo:{msg}")))
    }
}

#[tokio::test]
async fn apply_model_target_and_set_reasoning_effort_update_subsequent_turns() {
    let dir = tempdir().expect("create tempdir");
    let wire_a = Arc::new(ScriptedWire::from_turns([text_turn("from-a")]));
    let wire_b = Arc::new(ScriptedWire::from_turns([
        text_turn("from-b-1"),
        text_turn("from-b-2"),
    ]));
    let mut agent = AgentTestBuilder::new(dir.path()).wire(wire_a).build();

    let first: Vec<AgentEvent> = agent
        .run(vec![Message::user("first")], RunOptions::default())
        .collect()
        .await;
    assert!(first.contains(&AgentEvent::TextDelta("from-a".into())));

    let pricing = crate::catalog::ModelPricing {
        input: 3.0,
        output: 15.0,
        cache_read: 0.3,
        cache_write: 3.75,
    };
    let target = crate::subagent::ResolvedModelTarget {
        wire: Arc::clone(&wire_b) as Arc<dyn Wire>,
        model: crate::test_support::TEST_MODEL_ALT.to_owned(),
        provider: Some("anthropic".to_owned()),
        pricing: Some(pricing),
        display_name: Some("Alt Model".to_owned()),
        context_window: Some(256_000),
        max_output_tokens: Some(16_384),
        reasoning_effort: Some(ReasoningEffort::High),
        catalog_model: None,
        resolution: crate::subagent::ModelResolution::Inherited,
    };
    agent.apply_model_target(&target, None);

    assert_eq!(agent.config().model, crate::test_support::TEST_MODEL_ALT);
    assert_eq!(agent.config().provider.as_deref(), Some("anthropic"));
    assert_eq!(agent.config().pricing, Some(pricing));
    assert_eq!(agent.config().context_window, Some(256_000));
    assert_eq!(agent.config().max_output_tokens, Some(16_384));
    assert_eq!(agent.config().reasoning_effort, Some(ReasoningEffort::High));

    let second: Vec<AgentEvent> = agent
        .run(vec![Message::user("second")], RunOptions::default())
        .collect()
        .await;
    assert!(second.contains(&AgentEvent::TextDelta("from-b-1".into())));

    agent.set_reasoning_effort(Some(ReasoningEffort::Low));
    let third: Vec<AgentEvent> = agent
        .run(vec![Message::user("third")], RunOptions::default())
        .collect()
        .await;
    assert!(third.contains(&AgentEvent::TextDelta("from-b-2".into())));

    let wire_b_requests = wire_b.recorded_requests();
    assert_eq!(wire_b_requests.len(), 2);
    assert_eq!(
        wire_b_requests[0].model,
        crate::test_support::TEST_MODEL_ALT
    );
    assert_eq!(
        wire_b_requests[0].reasoning_effort,
        Some(ReasoningEffort::High)
    );
    assert_eq!(wire_b_requests[0].max_output_tokens, Some(16_384));
    assert_eq!(
        wire_b_requests[1].reasoning_effort,
        Some(ReasoningEffort::Low)
    );
}

#[tokio::test]
async fn apply_model_target_refreshes_clears_and_restores_attachment_resolver() {
    let dir = tempdir().expect("create tempdir");
    let wire_a = Arc::new(ScriptedWire::from_turns([]));
    let wire_b = Arc::new(ScriptedWire::from_turns([
        text_turn("image-ok"),
        text_turn("uncataloged-ok"),
    ]));

    let text_only = CatalogModel {
        id: TEST_MODEL.to_owned(),
        name: None,
        wire: crate::config::ProviderWire::OpenAi,
        context_window: 128_000,
        max_output_tokens: 16_384,
        supports_reasoning: false,
        supported_efforts: Vec::new(),
        input_modalities: vec![InputModality::Text],
        max_attachment_bytes: None,
        pricing: None,
    };
    let vision_model = CatalogModel {
        id: crate::test_support::TEST_MODEL_ALT.to_owned(),
        input_modalities: vec![InputModality::Text, InputModality::Image],
        ..text_only.clone()
    };

    let resolver = Arc::new(AttachmentResolver::new(
        AttachmentsConfig::default(),
        text_only.clone(),
    ));
    let mut agent = AgentTestBuilder::new(dir.path())
        .wire(wire_a)
        .build()
        .with_attachment_resolver(resolver);

    let image_msg = Message::new(
        Role::User,
        vec![ContentBlock::Attachment {
            media_type: "image/png".to_owned(),
            filename: Some("shot.png".to_owned()),
            source: AttachmentSource::Base64 {
                data: "iVBORw0KGgo=".to_owned(),
            },
        }],
    );

    let blocked: Vec<AgentEvent> = agent
        .run(vec![image_msg.clone()], RunOptions::default())
        .collect()
        .await;
    assert!(
        blocked
            .iter()
            .any(|event| matches!(event, AgentEvent::Error(msg) if msg.contains("image/png"))),
        "text-only model should reject image attachment: {blocked:?}"
    );

    let vision_target = crate::subagent::ResolvedModelTarget {
        wire: Arc::clone(&wire_b) as Arc<dyn Wire>,
        model: crate::test_support::TEST_MODEL_ALT.to_owned(),
        provider: Some("anthropic".to_owned()),
        pricing: None,
        display_name: None,
        context_window: Some(128_000),
        max_output_tokens: Some(16_384),
        reasoning_effort: None,
        catalog_model: None,
        resolution: crate::subagent::ModelResolution::Inherited,
    };
    agent.apply_model_target(&vision_target, Some(&vision_model));

    let allowed: Vec<AgentEvent> = agent
        .run(vec![image_msg.clone()], RunOptions::default())
        .collect()
        .await;
    assert!(allowed.contains(&AgentEvent::TextDelta("image-ok".into())));

    let uncataloged_target = crate::subagent::ResolvedModelTarget {
        model: "custom-uncataloged".to_owned(),
        ..vision_target.clone()
    };
    agent.apply_model_target(&uncataloged_target, None);
    assert!(agent.attachment_resolver().is_none());

    let passthrough: Vec<AgentEvent> = agent
        .run(vec![image_msg.clone()], RunOptions::default())
        .collect()
        .await;
    assert!(passthrough.contains(&AgentEvent::TextDelta("uncataloged-ok".into())));

    let restored_target = crate::subagent::ResolvedModelTarget {
        model: TEST_MODEL.to_owned(),
        ..vision_target
    };
    agent.apply_model_target(&restored_target, Some(&text_only));
    assert_eq!(
        agent.attachment_resolver().map(|r| r.model().id.as_str()),
        Some(TEST_MODEL)
    );

    let reblocked: Vec<AgentEvent> = agent
        .run(vec![image_msg], RunOptions::default())
        .collect()
        .await;
    assert!(
        reblocked
            .iter()
            .any(|event| matches!(event, AgentEvent::Error(msg) if msg.contains("image/png"))),
        "switching back to a catalog text-only model should restore attachment resolution: {reblocked:?}"
    );
}

#[tokio::test]
async fn apply_model_target_enforces_error_attachment_policy_without_catalog_model() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([]));

    let catalog_model = CatalogModel {
        id: TEST_MODEL.to_owned(),
        name: None,
        wire: crate::config::ProviderWire::OpenAi,
        context_window: 128_000,
        max_output_tokens: 16_384,
        supports_reasoning: false,
        supported_efforts: Vec::new(),
        input_modalities: vec![InputModality::Text, InputModality::Image],
        max_attachment_bytes: None,
        pricing: None,
    };
    let error_config = AttachmentsConfig {
        policy: crate::config::AttachmentPolicy::Error,
        ..AttachmentsConfig::default()
    };
    let resolver = Arc::new(AttachmentResolver::new(error_config, catalog_model));
    let mut agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .build()
        .with_attachment_resolver(resolver);

    let uncataloged_target = crate::subagent::ResolvedModelTarget {
        wire: Arc::clone(&wire) as Arc<dyn Wire>,
        model: crate::test_support::TEST_MODEL_ALT.to_owned(),
        provider: Some(crate::test_support::TEST_PROVIDER.to_owned()),
        pricing: None,
        display_name: None,
        context_window: Some(128_000),
        max_output_tokens: Some(16_384),
        reasoning_effort: None,
        catalog_model: None,
        resolution: crate::subagent::ModelResolution::Inherited,
    };
    agent.apply_model_target(&uncataloged_target, None);
    assert!(
        agent.attachment_resolver().is_some(),
        "policy = error must keep an attachment resolver after switching to an uncataloged model"
    );

    let image_msg = Message::new(
        Role::User,
        vec![ContentBlock::Attachment {
            media_type: "image/png".to_owned(),
            filename: Some("shot.png".to_owned()),
            source: AttachmentSource::Base64 {
                data: "iVBORw0KGgo=".to_owned(),
            },
        }],
    );
    let events: Vec<AgentEvent> = agent
        .run(vec![image_msg], RunOptions::default())
        .collect()
        .await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            AgentEvent::Error(msg)
                if msg.contains("image/png") && msg.contains("rejected by attachment policy")
        )),
        "uncataloged model must still reject non-text attachments under policy = error: {events:?}"
    );
    assert_eq!(wire.recorded_requests().len(), 0);
}

#[tokio::test]
async fn set_plugins_updates_attachment_resolver_template_across_uncataloged_model_switch() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([text_turn("converted-ok")]));

    let make_converter = |label: &'static str| async move {
        let manifest = PluginManifest {
            attachment_converters: vec!["application/pdf".into()],
            ..test_manifest(label)
        };
        Arc::new(
            ScriptedPlugin::new(manifest)
                .on_request("attachment/convert", move |_| {
                    ScriptedReply::Result(serde_json::json!({
                        "blocks": [{ "type": "text", "text": label }],
                    }))
                })
                .connect()
                .await
                .expect("connect scripted plugin"),
        )
    };

    let p1 = make_converter("from-p1").await;
    let p2 = make_converter("from-p2").await;
    let plugins_1 = Arc::new(PluginManager::from_clients(vec![Arc::clone(&p1)]));
    let plugins_2 = Arc::new(PluginManager::from_clients(vec![Arc::clone(&p2)]));

    let resolver = Arc::new(
        AttachmentResolver::new(AttachmentsConfig::default(), text_only_model())
            .with_plugins(plugins_1),
    );
    let mut agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .build()
        .with_attachment_resolver(resolver);

    let uncataloged = crate::subagent::ResolvedModelTarget {
        wire: Arc::clone(&wire) as Arc<dyn Wire>,
        model: "custom-uncataloged".to_owned(),
        provider: Some("openai".to_owned()),
        pricing: None,
        display_name: None,
        context_window: Some(128_000),
        max_output_tokens: Some(16_384),
        reasoning_effort: None,
        catalog_model: None,
        resolution: crate::subagent::ModelResolution::Inherited,
    };
    agent.apply_model_target(&uncataloged, None);
    assert!(agent.attachment_resolver().is_none());

    agent.set_plugins(Some(plugins_2));
    agent.set_attachment_resolver(None);
    _ = p1.shutdown().await;

    let cataloged = crate::subagent::ResolvedModelTarget {
        model: TEST_MODEL.to_owned(),
        ..uncataloged
    };
    agent.apply_model_target(&cataloged, Some(&text_only_model()));

    let events: Vec<AgentEvent> = agent
        .run(vec![pdf_user_message()], RunOptions::default())
        .collect()
        .await;
    assert!(
        events.contains(&AgentEvent::TextDelta("converted-ok".into())),
        "restored resolver should convert PDF using reloaded plugin P2: {events:?}"
    );
    let recorded = wire.recorded_requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].messages[0].content,
        vec![ContentBlock::Text {
            text: "from-p2".to_owned(),
        }]
    );

    _ = p2.shutdown().await;
}

#[tokio::test]
async fn set_plugins_updates_active_attachment_resolver() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([text_turn("converted-ok")]));

    let make_converter = |label: &'static str| async move {
        let manifest = PluginManifest {
            attachment_converters: vec!["application/pdf".into()],
            ..test_manifest(label)
        };
        Arc::new(
            ScriptedPlugin::new(manifest)
                .on_request("attachment/convert", move |_| {
                    ScriptedReply::Result(serde_json::json!({
                        "blocks": [{ "type": "text", "text": label }],
                    }))
                })
                .connect()
                .await
                .expect("connect scripted plugin"),
        )
    };

    let p1 = make_converter("from-p1").await;
    let p2 = make_converter("from-p2").await;
    let plugins_1 = Arc::new(PluginManager::from_clients(vec![Arc::clone(&p1)]));
    let plugins_2 = Arc::new(PluginManager::from_clients(vec![Arc::clone(&p2)]));

    let resolver = Arc::new(
        AttachmentResolver::new(AttachmentsConfig::default(), text_only_model())
            .with_plugins(plugins_1),
    );
    let mut agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .build()
        .with_attachment_resolver(resolver);

    agent.set_plugins(Some(plugins_2));
    _ = p1.shutdown().await;

    let events: Vec<AgentEvent> = agent
        .run(vec![pdf_user_message()], RunOptions::default())
        .collect()
        .await;

    assert!(
        events.contains(&AgentEvent::TextDelta("converted-ok".into())),
        "active resolver should convert PDF using reloaded plugin P2: {events:?}"
    );
    let recorded = wire.recorded_requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].messages[0].content,
        vec![ContentBlock::Text {
            text: "from-p2".to_owned(),
        }]
    );

    _ = p2.shutdown().await;
}

#[tokio::test]
async fn set_attachment_resolver_none_preserves_config_across_apply_model_target() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([]));

    let resolver = Arc::new(AttachmentResolver::new(
        AttachmentsConfig::default(),
        text_only_model(),
    ));
    let mut agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .build()
        .with_attachment_resolver(resolver);

    agent.set_attachment_resolver(None);
    assert!(agent.attachment_resolver().is_none());

    let target = crate::subagent::ResolvedModelTarget {
        wire: Arc::clone(&wire) as Arc<dyn Wire>,
        model: crate::test_support::TEST_MODEL_ALT.to_owned(),
        provider: Some(crate::test_support::TEST_PROVIDER.to_owned()),
        pricing: None,
        display_name: None,
        context_window: Some(128_000),
        max_output_tokens: Some(16_384),
        reasoning_effort: None,
        catalog_model: None,
        resolution: crate::subagent::ModelResolution::Inherited,
    };
    agent.apply_model_target(&target, Some(&text_only_model()));

    assert_eq!(
        agent.attachment_resolver().map(|r| r.model().id.as_str()),
        Some("text-only"),
        "clearing the active resolver on an uncataloged model must still restore resolution on cataloged model switch"
    );
}

#[tokio::test]
async fn multiple_usage_events_in_single_turn_emit_turn_usage_once_with_final_usage() {
    let final_usage = Usage {
        input_tokens: 100,
        output_tokens: 25,
        reasoning_tokens: 5,
        cache_read_tokens: 10,
        cache_write_tokens: 0,
    };
    let wire = Arc::new(ScriptedWire::from_turns([events_turn([
        ResponseEvent::TextDelta("Hello ".into()),
        ResponseEvent::Usage(Usage {
            input_tokens: 100,
            output_tokens: 5,
            reasoning_tokens: 0,
            cache_read_tokens: 10,
            cache_write_tokens: 0,
        }),
        ResponseEvent::TextDelta("world".into()),
        ResponseEvent::Usage(Usage {
            input_tokens: 100,
            output_tokens: 15,
            reasoning_tokens: 2,
            cache_read_tokens: 10,
            cache_write_tokens: 0,
        }),
        ResponseEvent::Usage(final_usage),
        ResponseEvent::Done(StopReason::EndTurn),
    ])]));

    let dir = tempdir().expect("create tempdir");
    let agent = AgentTestBuilder::new(dir.path()).wire(wire).build();

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("hi")], RunOptions::default())
        .collect()
        .await;

    let usage_events: Vec<Usage> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::TurnUsage(usage) => Some(*usage),
            _ => None,
        })
        .collect();
    assert_eq!(usage_events, vec![final_usage]);
}

#[tokio::test]
async fn agent_ingests_file_snapshots_on_success_and_always_unlinks_staged_temps() {
    let dir = tempdir().expect("tempdir");
    let target = dir.path().join("f.rs");
    let store = Arc::new(std::sync::Mutex::new(
        crate::session::SessionStore::open_in_memory().expect("store"),
    ));
    store
        .lock()
        .unwrap()
        .create_session("s1", "Snap", TEST_MODEL, "/tmp")
        .expect("create");

    let staged_ok = write_test_staged_snapshot();
    let mut reg_ok = ToolRegistry::new();
    reg_ok.register(Arc::new(SnapshotTestTool {
        is_error: false,
        staged_path: staged_ok.clone(),
        target_path: target.clone(),
    }));
    let agent_ok = AgentTestBuilder::new(dir.path())
        .session_mode(crate::permissions::SessionMode::Yolo)
        .tools(reg_ok)
        .turns([
            tool_call_turn("call-ok", "snap_edit", serde_json::json!({})),
            text_turn("done"),
        ])
        .build()
        .with_session(Arc::clone(&store), "s1");
    let _: Vec<_> = agent_ok
        .run(vec![Message::user("go")], RunOptions::default())
        .collect()
        .await;
    assert!(!staged_ok.exists(), "staged temp must be unlinked");
    assert_eq!(
        store
            .lock()
            .unwrap()
            .list_file_snapshots("s1")
            .unwrap()
            .len(),
        1
    );

    let staged_err = write_test_staged_snapshot();
    let mut reg_err = ToolRegistry::new();
    reg_err.register(Arc::new(SnapshotTestTool {
        is_error: true,
        staged_path: staged_err.clone(),
        target_path: target.clone(),
    }));
    let agent_err = AgentTestBuilder::new(dir.path())
        .session_mode(crate::permissions::SessionMode::Yolo)
        .tools(reg_err)
        .turns([
            tool_call_turn("call-err", "snap_edit", serde_json::json!({})),
            text_turn("done"),
        ])
        .build()
        .with_session(Arc::clone(&store), "s1");
    let _: Vec<_> = agent_err
        .run(vec![Message::user("go")], RunOptions::default())
        .collect()
        .await;
    assert!(!staged_err.exists(), "error staged temp must be unlinked");
    assert_eq!(
        store
            .lock()
            .unwrap()
            .list_file_snapshots("s1")
            .unwrap()
            .len(),
        1
    );

    let staged_detached = write_test_staged_snapshot();
    let mut reg_detached = ToolRegistry::new();
    reg_detached.register(Arc::new(SnapshotTestTool {
        is_error: false,
        staged_path: staged_detached.clone(),
        target_path: target,
    }));
    let agent_detached = AgentTestBuilder::new(dir.path())
        .session_mode(crate::permissions::SessionMode::Yolo)
        .tools(reg_detached)
        .turns([
            tool_call_turn("call-detached", "snap_edit", serde_json::json!({})),
            text_turn("done"),
        ])
        .build();
    let _: Vec<_> = agent_detached
        .run(vec![Message::user("go")], RunOptions::default())
        .collect()
        .await;
    assert!(
        !staged_detached.exists(),
        "detached staged temp must be unlinked"
    );
}

#[tokio::test]
async fn tool_progress_sanitizes_drops_blank_and_suppresses_post_completion_updates() {
    let dir = tempdir().expect("create tempdir");
    let captured_sink: Arc<Mutex<Option<ToolProgressSink>>> = Arc::new(Mutex::new(None));
    let second_turn_gate = Arc::new(Notify::new());
    let wire = Arc::new(GatedSecondTurnWire {
        turn: AtomicUsize::new(0),
        call_id: "call_1",
        tool_name: "progress_tool",
        second_turn_gate: Arc::clone(&second_turn_gate),
    });
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(ProgressReportingTool {
        captured_sink: Arc::clone(&captured_sink),
    }));
    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(registry)
        .session_mode(SessionMode::Yolo)
        .build();

    let mut stream = agent.run(vec![Message::user("run progress")], RunOptions::default());
    let mut before_result = Vec::new();
    while let Some(event) = stream.next().await {
        let is_result = matches!(event, AgentEvent::ToolResult { .. });
        before_result.push(event);
        if is_result {
            break;
        }
    }

    let sink = captured_sink
        .lock()
        .expect("lock captured_sink")
        .clone()
        .expect("tool should receive progress sink");
    sink.report("late after completion");
    second_turn_gate.notify_one();

    let mut after_result = Vec::new();
    while let Some(event) = stream.next().await {
        after_result.push(event);
    }

    assert_eq!(
        before_result,
        vec![
            AgentEvent::ToolCallStart {
                id: "call_1".into(),
                name: "progress_tool".into(),
                arguments: json!({}),
                summary: None,
            },
            AgentEvent::ToolProgress {
                call_id: "call_1".into(),
                name: "progress_tool".into(),
                detail: "scanning files".into(),
            },
            AgentEvent::ToolProgress {
                call_id: "call_1".into(),
                name: "progress_tool".into(),
                detail: "step 2".into(),
            },
            AgentEvent::ToolResult {
                call_id: "call_1".into(),
                name: "progress_tool".into(),
                content: "done".into(),
                is_error: false,
                display: None,
            },
        ]
    );
    assert!(
        !after_result
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolProgress { .. })),
        "progress reported after tool completion must be dropped: {after_result:?}"
    );
    assert!(
        after_result
            .iter()
            .any(|event| matches!(event, AgentEvent::Done { .. }))
    );
}

#[tokio::test]
async fn tool_progress_suppresses_updates_after_cancellation() {
    let dir = tempdir().expect("create tempdir");
    let started = Arc::new(Notify::new());
    let captured_sink: Arc<Mutex<Option<ToolProgressSink>>> = Arc::new(Mutex::new(None));
    let second_turn_gate = Arc::new(Notify::new());
    let wire = Arc::new(GatedSecondTurnWire {
        turn: AtomicUsize::new(0),
        call_id: "call_cancel",
        tool_name: "slow_tool",
        second_turn_gate: Arc::clone(&second_turn_gate),
    });
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(CancellableProgressTool {
        started: Arc::clone(&started),
        captured_sink: Arc::clone(&captured_sink),
    }));
    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(registry)
        .session_mode(SessionMode::Yolo)
        .build();
    let (steering_tx, steering_rx) = steering_channel();

    let mut stream = agent.run(
        vec![Message::user("run slow tool")],
        RunOptions::default().with_steering(steering_rx),
    );
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        let saw_working = matches!(
            &event,
            AgentEvent::ToolProgress {
                call_id,
                name,
                detail,
            } if call_id == "call_cancel" && name == "slow_tool" && detail == "working"
        );
        events.push(event);
        if saw_working {
            break;
        }
    }
    started.notified().await;
    steering_tx
        .send("switch task", SteeringMode::Interrupt)
        .expect("send interrupt steering");

    while let Some(event) = stream.next().await {
        let is_result = matches!(event, AgentEvent::ToolResult { .. });
        events.push(event);
        if is_result {
            break;
        }
    }

    let sink = captured_sink
        .lock()
        .expect("lock captured_sink")
        .clone()
        .expect("slow tool should receive progress sink");
    sink.report("late after cancel");
    second_turn_gate.notify_one();

    while let Some(event) = stream.next().await {
        events.push(event);
    }

    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolResult {
            call_id,
            is_error: true,
            content,
            ..
        } if call_id == "call_cancel" && content == crate::CANCELLED_BY_USER_MESSAGE
    )));
    assert!(
        !events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolProgress { detail, .. } if detail == "late after cancel"
        )),
        "progress reported after cancellation must be dropped: {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 2,
                ..
            }
        )),
        "second turn should complete after interrupt steering: {events:?}"
    );
}

struct SnapshotTestTool {
    is_error: bool,
    staged_path: std::path::PathBuf,
    target_path: std::path::PathBuf,
}

#[async_trait::async_trait]
impl crate::tools::Tool for SnapshotTestTool {
    fn spec(&self) -> crate::message::ToolSpec {
        crate::message::ToolSpec {
            name: "snap_edit".into(),
            description: "emits a staged snapshot".into(),
            input_schema: serde_json::json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(
        &self,
        _ctx: &crate::tools::ToolContext,
        _args: serde_json::Value,
    ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
        let snap = ox_protocol::plugin::FileChangeSnapshot {
            path: self.target_path.clone(),
            existed: true,
            staged_pre_path: Some(self.staged_path.clone()),
            pre_size_bytes: Some(5),
            pre_mode: Some(0o644),
            oversized: false,
            post_sha256: "abc".into(),
        };
        let out = if self.is_error {
            crate::tools::ToolOutput::error("failed")
        } else {
            crate::tools::ToolOutput::ok("ok")
        };
        Ok(out.with_file_changes(vec![snap]))
    }
}

fn write_test_staged_snapshot() -> std::path::PathBuf {
    let mut temp = tempfile::Builder::new()
        .prefix("ox-snap-")
        .tempfile()
        .expect("tempfile");
    temp.write_all(b"prior").expect("write");
    temp.into_temp_path().keep().expect("keep")
}

struct GatedSecondTurnWire {
    turn: AtomicUsize,
    call_id: &'static str,
    tool_name: &'static str,
    second_turn_gate: Arc<Notify>,
}

#[async_trait]
impl Wire for GatedSecondTurnWire {
    async fn stream(&self, _req: Request) -> Result<EventStream, ClientError> {
        if self.turn.fetch_add(1, Ordering::SeqCst) == 0 {
            let events = vec![
                Ok(ResponseEvent::ToolCall {
                    id: self.call_id.into(),
                    name: self.tool_name.into(),
                    arguments: json!({}),
                    thought_signature: None,
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ];
            return Ok(Box::pin(stream::iter(events)));
        }

        self.second_turn_gate.notified().await;
        let events = vec![
            Ok(ResponseEvent::TextDelta("finished".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ];
        Ok(Box::pin(stream::iter(events)))
    }
}

struct ProgressReportingTool {
    captured_sink: Arc<Mutex<Option<ToolProgressSink>>>,
}

#[async_trait]
impl Tool for ProgressReportingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "progress_tool".into(),
            description: "reports live progress updates".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        *self.captured_sink.lock().expect("lock captured_sink") = ctx.progress.clone();
        ctx.report_progress("  scanning\n\tfiles\x07  ");
        ctx.report_progress("   \t\r\n  ");
        ctx.report_progress("\x1b[31m   \x1b[0m");
        ctx.report_progress(concat!("\x1b[31m", "step 2\x1b[0m"));
        Ok(ToolOutput::ok("done"))
    }
}

struct CancellableProgressTool {
    started: Arc<Notify>,
    captured_sink: Arc<Mutex<Option<ToolProgressSink>>>,
}

#[async_trait]
impl Tool for CancellableProgressTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "slow_tool".into(),
            description: "blocks until cancelled".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        *self.captured_sink.lock().expect("lock captured_sink") = ctx.progress.clone();
        ctx.report_progress("working");
        self.started.notify_one();
        std::future::pending::<()>().await;
        unreachable!()
    }
}

#[tokio::test]
async fn detach_handle_arms_backgroundable_tool_and_disarms_after_detach() {
    struct DetachableTool {
        started: Arc<Notify>,
    }

    #[async_trait]
    impl Tool for DetachableTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "detachable".into(),
                description: "waits for detach signal".into(),
                input_schema: json!({ "type": "object" }),
                deferred: false,
                read_only: true,
                backgroundable: true,
                subagent_only: false,
                display_arg: None,
            }
        }

        fn supports_background(&self) -> bool {
            true
        }

        async fn execute(&self, ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
            self.started.notify_one();
            ctx.detach.cancelled().await;
            Ok(ToolOutput::ok("detached to background"))
        }
    }

    let started = Arc::new(Notify::new());
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(DetachableTool {
        started: Arc::clone(&started),
    }));

    let wire = ScriptedWire::from_turns([
        tool_call_turn("call_1", "detachable", json!({})),
        text_turn("continued after detach"),
    ]);

    let detach = crate::agent::DetachHandle::new();
    assert!(!detach.can_detach());
    assert!(!detach.request_detach());

    let agent = AgentTestBuilder::new("/tmp")
        .wire(Arc::new(wire))
        .tools(tools)
        .build();
    let mut stream = agent.run(
        vec![Message::user("run detachable")],
        RunOptions::default().with_detach(detach.clone()),
    );

    let detach_for_task = detach.clone();
    let trigger = tokio::spawn(async move {
        started.notified().await;
        assert!(detach_for_task.can_detach());
        assert!(detach_for_task.request_detach());
    });

    let mut saw_detached_result = false;
    let mut final_text = String::new();
    while let Some(event) = stream.next().await {
        match event {
            AgentEvent::ToolResult { content, .. } if content == "detached to background" => {
                saw_detached_result = true;
            }
            AgentEvent::TextDelta(delta) => final_text.push_str(&delta),
            _ => {}
        }
    }
    trigger.await.expect("trigger task");

    assert!(saw_detached_result);
    assert_eq!(final_text, "continued after detach");
    assert!(!detach.can_detach(), "DetachGuard must disarm on tool exit");
}

#[test]
fn detach_handle_disarms_immediately_on_request_detach_while_guard_alive() {
    let detach = crate::agent::DetachHandle::new();
    let token = crate::agent::CancellationToken::new();
    let guard = detach.arm_for_test(token.clone());

    assert!(detach.can_detach());
    assert!(detach.request_detach());
    assert!(token.is_cancelled());
    assert!(
        !detach.can_detach(),
        "can_detach must become false immediately after request_detach while guard is alive"
    );
    assert!(
        !detach.request_detach(),
        "repeated request_detach while guard is alive must return false"
    );

    drop(guard);
    assert!(!detach.can_detach());
}

#[tokio::test]
async fn agent_caps_oversized_tool_output_and_preserves_display_and_spill_file() {
    struct OversizedTool;

    #[async_trait]
    impl Tool for OversizedTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "oversized".to_owned(),
                description: "Returns oversized output.".to_owned(),
                input_schema: json!({ "type": "object" }),
                deferred: false,
                read_only: true,
                backgroundable: false,
                subagent_only: false,
                display_arg: None,
            }
        }

        async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
            let body = format!(
                "START_PAYLOAD\n{}\nEND_PAYLOAD",
                "a".repeat(crate::agent::tool_output::TOOL_OUTPUT_MAX_BYTES + 2_048)
            );
            Ok(ToolOutput::ok(body).with_display(json!({ "kind": "kept" })))
        }
    }

    let dir = tempdir().expect("create tempdir");
    let spill_root = dir.path().join("spills");
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_big", "oversized", json!({})),
        text_turn("done"),
    ]));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(OversizedTool));
    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools)
        .build()
        .with_tool_output_spill_root(spill_root.clone());

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("run oversized")], RunOptions::default())
        .collect()
        .await;

    let (result_content, result_display) = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolResult {
                call_id,
                content,
                display,
                ..
            } if call_id == "call_big" => Some((content.clone(), display.clone())),
            _ => None,
        })
        .expect("ToolResult event");

    assert_eq!(result_display, Some(json!({ "kind": "kept" })));
    assert!(result_content.starts_with("START_PAYLOAD\n"));
    assert!(result_content.ends_with("\nEND_PAYLOAD"));
    assert!(result_content.contains("[tool output truncated:"));

    let saved_path = result_content
        .split("Full output saved to ")
        .nth(1)
        .and_then(|rest| rest.split(']').next())
        .expect("spill path in truncated tool output");
    assert!(std::path::Path::new(saved_path).starts_with(&spill_root));
    let spilled = std::fs::read_to_string(saved_path).expect("read spilled output");
    assert!(spilled.starts_with("START_PAYLOAD\n"));
    assert!(spilled.ends_with("\nEND_PAYLOAD"));
    assert!(spilled.len() > crate::agent::tool_output::TOOL_OUTPUT_MAX_BYTES);

    let second_req = &wire.recorded_requests()[1];
    let sent_tool_result = second_req
        .messages
        .iter()
        .flat_map(|msg| &msg.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                call_id, content, ..
            } if call_id == "call_big" => Some(content.as_str()),
            _ => None,
        })
        .expect("tool result sent to model");
    assert_eq!(sent_tool_result, result_content);
}

#[tokio::test]
async fn agent_forwards_user_intent_to_permission_hooks_without_hook_or_peer_pollution() {
    let dir = tempdir().expect("create tempdir");
    let (plugin, captured) = connect_intent_capture_plugin().await;

    let (steer_tx, steer_rx) = steering_channel();
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("c1", "mutate", json!({})),
        tool_call_turn("c2", "mutate", json!({})),
        tool_call_turn("c3", "mutate", json!({})),
        text_turn("done"),
    ]));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(SteeringMutatingTool {
        calls: AtomicUsize::new(0),
        peer_tx: steer_tx.clone(),
        user_tx: steer_tx,
    }));

    let mut agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(tools)
        .build();
    agent.set_hooks(HookRunner::default().with_plugins(vec![Arc::clone(&plugin)]));
    agent.set_session_mode(SessionMode::Auto);

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("Deploy local preview")],
            RunOptions::default().with_steering(steer_rx),
        )
        .collect()
        .await;
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Done { .. })));

    let perm_prompts: Vec<String> = captured
        .lock()
        .expect("lock")
        .iter()
        .filter(|params| params["event"] == json!("PermissionRequest"))
        .map(|params| {
            params["prompt"]
                .as_str()
                .expect("permission prompt")
                .to_owned()
        })
        .collect();
    assert_eq!(perm_prompts.len(), 3);
    // Initial prompt is captured before UserPromptSubmit hook injection.
    assert_eq!(perm_prompts[0], "Deploy local preview");
    // PeerMail steering must leave the previous user intent intact.
    assert_eq!(perm_prompts[1], "Deploy local preview");
    // User steering replaces user intent before UserPromptSubmit hook injection.
    assert_eq!(perm_prompts[2], "Updated user goal");

    _ = plugin.shutdown().await;
}

#[tokio::test]
async fn agent_caps_oversized_user_intent_and_skips_background_notifications() {
    let dir = tempdir().expect("create tempdir");
    let (plugin, captured) = connect_intent_capture_plugin().await;
    let oversized_prompt = format!(
        "USER_INTENT_HEAD {}",
        "z".repeat(crate::agent::MAX_PERMISSION_USER_PROMPT_BYTES + 256)
    );
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("c1", "mutate", json!({})),
        text_turn("done"),
    ]));
    let (steer_tx, _steer_rx) = steering_channel();
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(SteeringMutatingTool {
        calls: AtomicUsize::new(2),
        peer_tx: steer_tx.clone(),
        user_tx: steer_tx,
    }));

    let mut agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(tools)
        .build();
    agent.set_hooks(HookRunner::default().with_plugins(vec![Arc::clone(&plugin)]));
    agent.set_session_mode(SessionMode::Auto);

    let mut bg_msg = Message::user("Background notice must be ignored");
    bg_msg.display = Some(Box::new(MessageDisplay::BackgroundNotifications {
        notifications: Vec::new(),
    }));
    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user(oversized_prompt), bg_msg],
            RunOptions::default(),
        )
        .collect()
        .await;
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Done { .. })));

    let perm_prompt = captured
        .lock()
        .expect("lock")
        .iter()
        .find(|params| params["event"] == json!("PermissionRequest"))
        .and_then(|params| params["prompt"].as_str())
        .expect("permission prompt")
        .to_owned();
    assert!(perm_prompt.starts_with("USER_INTENT_HEAD "));
    assert!(perm_prompt.ends_with(" [truncated]"));
    assert!(perm_prompt.len() <= crate::agent::MAX_PERMISSION_USER_PROMPT_BYTES);

    _ = plugin.shutdown().await;
}

#[tokio::test]
async fn agent_omits_user_prompt_on_permission_hooks_for_peer_mail_origin() {
    let dir = tempdir().expect("create tempdir");
    let (plugin, captured) = connect_intent_capture_plugin().await;
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("c1", "mutate", json!({})),
        text_turn("done"),
    ]));
    let (steer_tx, _steer_rx) = steering_channel();
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(SteeringMutatingTool {
        calls: AtomicUsize::new(2),
        peer_tx: steer_tx.clone(),
        user_tx: steer_tx,
    }));

    let mut agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(tools)
        .build();
    agent.set_hooks(HookRunner::default().with_plugins(vec![Arc::clone(&plugin)]));
    agent.set_session_mode(SessionMode::Auto);

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("Peer mail waking teammate")],
            RunOptions::default().with_prompt_origin(SteeringOrigin::PeerMail),
        )
        .collect()
        .await;
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Done { .. })));

    let perm_req = captured
        .lock()
        .expect("lock")
        .iter()
        .find(|params| params["event"] == json!("PermissionRequest"))
        .cloned()
        .expect("PermissionRequest hook call");
    assert!(
        perm_req.get("prompt").is_none(),
        "PeerMail origin must not forward prompt to PermissionRequest: {perm_req}"
    );

    _ = plugin.shutdown().await;
}

async fn connect_intent_capture_plugin()
-> (Arc<crate::plugin::PluginClient>, Arc<Mutex<Vec<Value>>>) {
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured_ref = Arc::clone(&captured);
    let plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            capabilities: PluginCapabilities {
                permission_classifier: true,
                ..PluginCapabilities::default()
            },
            hooks: vec![
                PluginHookSubscription {
                    event: HookEvent::UserPromptSubmit,
                    matchers: Vec::new(),
                    on_error: HookErrorPolicy::Allow,
                    stage: None,
                },
                PluginHookSubscription {
                    event: HookEvent::PermissionRequest,
                    matchers: Vec::new(),
                    on_error: HookErrorPolicy::Allow,
                    stage: Some(PermissionHookStage::Classifier),
                },
            ],
            ..PluginManifest::new("intent-guard", "0.1.0")
        })
        .on_request("hook/invoke", move |params| {
            let event = params["event"].as_str().unwrap_or_default().to_owned();
            captured_ref.lock().expect("lock").push(params);
            if event == "UserPromptSubmit" {
                ScriptedReply::Result(json!({
                    "systemMessage": "HOOK_INJECTED_CONTEXT_MUST_NOT_APPEAR",
                }))
            } else {
                ScriptedReply::Result(json!({
                    "hookSpecificOutput": {
                        "permissionDecision": "allow",
                        "permissionDecisionReason": "ok",
                    }
                }))
            }
        })
        .connect()
        .await
        .expect("connect intent-guard plugin"),
    );
    (plugin, captured)
}

struct SteeringMutatingTool {
    calls: AtomicUsize,
    peer_tx: SteeringSender,
    user_tx: SteeringSender,
}

#[async_trait]
impl Tool for SteeringMutatingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "mutate".to_owned(),
            description: "Mutating tool.".to_owned(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        if idx == 0 {
            self.peer_tx
                .send(
                    SteeringMessage::peer_mail("PEER_MAIL_MUST_NOT_REPLACE"),
                    SteeringMode::Queue,
                )
                .expect("queue peer mail");
        } else if idx == 1 {
            self.user_tx
                .send(
                    SteeringMessage::text("Updated user goal"),
                    SteeringMode::Queue,
                )
                .expect("queue user steering");
        }
        Ok(ToolOutput::ok("ok"))
    }
}
