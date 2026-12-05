use std::sync::Arc;

use async_trait::async_trait;
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use tempfile::tempdir;

use super::super::{Agent, AgentConfig, AgentEvent, AgentStopReason};
use crate::attachments::AttachmentResolver;
use crate::catalog::{CatalogModel, InputModality};
use crate::client::{ClientError, ReasoningEffort, ResponseEvent, StopReason, Usage, Wire};
use crate::config::{AttachmentPolicy, AttachmentsConfig, ProviderWire};
use crate::message::{AttachmentSource, ContentBlock, Message, Role};
use crate::plugin::{PluginManager, PluginManifest};
use crate::test_support::{ScriptedPlugin, ScriptedReply, ScriptedWire};
use crate::tools::{ToolContext, ToolRegistry};

#[tokio::test]
async fn single_turn_text_and_thinking() {
    let wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
        Ok(ResponseEvent::ReasoningDelta {
            text: "plan".into(),
            signature: Some("sig-1".into()),
        }),
        Ok(ResponseEvent::TextDelta("Hello ".into())),
        Ok(ResponseEvent::TextDelta("world".into())),
        Ok(ResponseEvent::Usage(Usage {
            input_tokens: 10,
            output_tokens: 5,
            reasoning_tokens: 2,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        })),
        Ok(ResponseEvent::Done(StopReason::EndTurn)),
    ])]));

    let dir = tempdir().expect("create tempdir");
    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("mock-model"),
    );

    let events: Vec<AgentEvent> = agent.run(vec![Message::user("hi")]).collect().await;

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
    let wire = Arc::new(ScriptedWire::new(vec![
        Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "call_1".into(),
                name: "write".into(),
                arguments: json!({ "path": "note.txt", "content": "hello\n" }),
                thought_signature: Some("sig-call-1".into()),
            }),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ]),
        Ok(vec![
            Ok(ResponseEvent::TextDelta("Wrote note.txt.".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
    ]));

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::with_defaults()),
        ToolContext::new(dir.path()),
        AgentConfig::new("mock-model"),
    );

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("write a file")])
        .collect()
        .await;

    assert!(matches!(
        &events[0],
        AgentEvent::ToolCallStart { id, name, .. } if id == "call_1" && name == "write"
    ));
    assert!(matches!(
        &events[1],
        AgentEvent::ToolResult { call_id, name, is_error, .. }
            if call_id == "call_1" && name == "write" && !is_error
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
    let wire = Arc::new(ScriptedWire::new(vec![
        Ok(vec![
            Ok(ResponseEvent::RedactedReasoning("opaque-blob".into())),
            Ok(ResponseEvent::ToolCall {
                id: "call_sig".into(),
                name: "write".into(),
                arguments: json!({ "path": "sig.txt", "content": "ok\n" }),
                thought_signature: Some("sig-call-1".into()),
            }),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ]),
        Ok(vec![
            Ok(ResponseEvent::TextDelta("Done.".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
    ]));

    let mut cfg = AgentConfig::new("mock-model");
    cfg.reasoning_effort = Some(ReasoningEffort::High);

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::with_defaults()),
        ToolContext::new(dir.path()),
        cfg,
    );

    let events: Vec<AgentEvent> = agent.run(vec![Message::user("go")]).collect().await;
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
async fn tool_error_is_returned_to_model_without_crashing() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::new(vec![
        Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "call_missing".into(),
                name: "nonexistent".into(),
                arguments: json!({}),
                thought_signature: None,
            }),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ]),
        Ok(vec![
            Ok(ResponseEvent::TextDelta("Recovered.".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
    ]));

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::with_defaults()),
        ToolContext::new(dir.path()),
        AgentConfig::new("mock-model"),
    );

    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("try unknown tool")])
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
async fn stops_when_max_turns_reached() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::new(vec![
        Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "call_1".into(),
                name: "nonexistent".into(),
                arguments: json!({}),
                thought_signature: None,
            }),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ]),
        Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "call_2".into(),
                name: "nonexistent".into(),
                arguments: json!({}),
                thought_signature: None,
            }),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ]),
    ]));

    let mut cfg = AgentConfig::new("mock-model");
    cfg.max_turns = 2;

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        cfg,
    );

    let events: Vec<AgentEvent> = agent.run(vec![Message::user("loop")]).collect().await;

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
async fn emits_error_on_wire_or_stream_failure() {
    let dir = tempdir().expect("create tempdir");

    let connect_wire = Arc::new(ScriptedWire::new(vec![Err(ClientError::StreamParse(
        "connect failed".into(),
    ))]));
    let agent = Agent::new(
        connect_wire,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("mock-model"),
    );
    let events: Vec<AgentEvent> = agent.run(vec![Message::user("hi")]).collect().await;
    assert_eq!(
        events,
        vec![AgentEvent::Error(
            "stream parse error: connect failed".into()
        )]
    );

    let midstream_wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
        Ok(ResponseEvent::TextDelta("partial".into())),
        Err(ClientError::StreamParse("truncated".into())),
    ])]));
    let agent = Agent::new(
        midstream_wire,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("mock-model"),
    );
    let events: Vec<AgentEvent> = agent.run(vec![Message::user("hi")]).collect().await;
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
    let wire = Arc::new(ScriptedWire::new(vec![Ok(Vec::new())]));
    let agent = Agent::new(
        wire,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("mock-model"),
    );

    let events: Vec<AgentEvent> = agent.run(vec![Message::user("hi")]).collect().await;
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
async fn zero_max_turns_and_signature_only_reasoning() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::new(Vec::new()));
    let mut cfg = AgentConfig::new("mock-model");
    cfg.max_turns = 0;

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        cfg,
    );
    let events: Vec<AgentEvent> = agent.run(vec![Message::user("hi")]).collect().await;
    assert!(matches!(
        &events[0],
        AgentEvent::Done {
            reason: AgentStopReason::MaxTurnsReached,
            turns: 0,
            ..
        }
    ));
    assert_eq!(wire.recorded_requests(), []);

    let sig_wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
        Ok(ResponseEvent::ReasoningDelta {
            text: String::new(),
            signature: Some("sig-only".into()),
        }),
        Ok(ResponseEvent::Done(StopReason::EndTurn)),
    ])]));
    let agent = Agent::new(
        sig_wire,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("mock-model"),
    );
    let events: Vec<AgentEvent> = agent.run(vec![Message::user("hi")]).collect().await;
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

#[tokio::test]
async fn agent_resolves_attachments_before_wire_stream_and_reports_errors() {
    let model = CatalogModel {
        id: "text-only".into(),
        name: None,
        wire: ProviderWire::OpenAi,
        context_window: 128_000,
        max_output_tokens: 4_096,
        supports_reasoning: false,
        supported_efforts: Vec::new(),
        input_modalities: vec![InputModality::Text],
        max_attachment_bytes: None,
    };
    let manifest = PluginManifest {
        name: "pdf-converter".into(),
        version: "0.1.0".into(),
        tools: Vec::new(),
        commands: Vec::new(),
        hooks: Vec::new(),
        prompt_sections: Vec::new(),
        attachment_converters: vec!["application/pdf".into()],
        hints: Vec::new(),
        compaction: false,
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
        AttachmentResolver::new(AttachmentsConfig::default(), model.clone()).with_plugins(plugins),
    );

    let wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
        Ok(ResponseEvent::TextDelta("ok".into())),
        Ok(ResponseEvent::Done(StopReason::EndTurn)),
    ])]));
    let dir = tempdir().unwrap();
    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("text-only"),
    )
    .with_attachment_resolver(resolver);

    let user_msg = Message {
        role: Role::User,
        content: vec![ContentBlock::Attachment {
            media_type: "application/pdf".into(),
            filename: Some("report.pdf".into()),
            source: AttachmentSource::Base64 {
                data: "aGVsbG8=".into(),
            },
        }],
    };

    let events: Vec<_> = agent.run(vec![user_msg.clone()]).collect().await;
    assert!(matches!(events.last(), Some(AgentEvent::Done { .. })));
    let recorded = wire.recorded_requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].messages[0].content,
        vec![ContentBlock::Text {
            text: "extracted pdf text".into(),
        }]
    );

    // Policy::Error emits AgentEvent::Error without calling wire.
    let err_resolver = Arc::new(AttachmentResolver::new(
        AttachmentsConfig {
            policy: AttachmentPolicy::Error,
            ..AttachmentsConfig::default()
        },
        model,
    ));
    let unused_wire = Arc::new(ScriptedWire::new(Vec::new()));
    let err_agent = Agent::new(
        Arc::clone(&unused_wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("text-only"),
    )
    .with_attachment_resolver(err_resolver);

    let err_events: Vec<_> = err_agent.run(vec![user_msg]).collect().await;
    assert!(matches!(
        err_events.as_slice(),
        [AgentEvent::Error(msg)] if msg.contains("application/pdf")
    ));
    assert_eq!(unused_wire.recorded_requests().len(), 0);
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
async fn agent_defers_tool_schemas_until_loaded_and_executes_tool() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::new(vec![
        Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "call_load".into(),
                name: crate::tools::LOAD_TOOL_SCHEMAS_NAME.into(),
                arguments: json!({ "names": ["mcp__echo"] }),
                thought_signature: None,
            }),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ]),
        Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "call_echo".into(),
                name: "mcp__echo".into(),
                arguments: json!({ "msg": "hi" }),
                thought_signature: None,
            }),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ]),
        Ok(vec![
            Ok(ResponseEvent::TextDelta("All done.".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
    ]));

    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(DeferredEchoTool { name: "mcp__echo" }));

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(registry),
        ToolContext::new(dir.path()),
        AgentConfig::new("mock-model"),
    );

    let events: Vec<AgentEvent> = agent.run(vec![Message::user("Use echo")]).collect().await;

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 3);

    // Turn 1: deferred tool is omitted, `load_tool_schemas` is exposed.
    let turn1_tools: Vec<&str> = requests[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(turn1_tools, vec![crate::tools::LOAD_TOOL_SCHEMAS_NAME]);

    // Turn 2 & 3: `mcp__echo` schema is now active alongside `load_tool_schemas`.
    let turn2_tools: Vec<&str> = requests[1].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        turn2_tools,
        vec!["mcp__echo", crate::tools::LOAD_TOOL_SCHEMAS_NAME]
    );

    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::ToolResult { name, content, is_error: false, .. }
            if name == "mcp__echo" && content == "echo:hi"
    )));
}
