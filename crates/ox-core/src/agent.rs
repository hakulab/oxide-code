//! Multi-turn streaming agent loop coordinating a [`Wire`] and [`ToolRegistry`].

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use futures_util::{Stream, StreamExt as _};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::client::{ReasoningEffort, Request, ResponseEvent, StopReason, Usage, Wire};
use crate::hooks::{HookInput, HookOutcome, HookRunner};
use crate::message::{ContentBlock, Message, Role};
use crate::tools::{ToolContext, ToolOutput, ToolRegistry};

/// Default maximum number of model turns before an [`Agent`] stops.
pub const DEFAULT_MAX_TURNS: usize = 32;

/// Configuration for a multi-turn [`Agent`] run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentConfig {
    /// Wire model identifier passed in each completion request.
    pub model: String,
    /// Optional system instruction sent with each turn.
    pub system: Option<String>,
    /// Optional maximum output tokens per turn.
    pub max_output_tokens: Option<u32>,
    /// Optional reasoning effort level per turn.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Maximum number of model turns before stopping.
    pub max_turns: usize,
}

impl AgentConfig {
    /// Creates an [`AgentConfig`] for `model` with [`DEFAULT_MAX_TURNS`].
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            system: None,
            max_output_tokens: None,
            reasoning_effort: None,
            max_turns: DEFAULT_MAX_TURNS,
        }
    }
}

/// Reason the agent loop terminated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentStopReason {
    /// Model finished without requesting further tool calls.
    Completed(StopReason),
    /// Reached [`AgentConfig::max_turns`] while tool calls were still pending.
    MaxTurnsReached,
}

/// Incremental event emitted while an [`Agent`] executes a multi-turn run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentEvent {
    /// Incremental plain text output from the model.
    TextDelta(String),
    /// Incremental reasoning / thinking text from the model.
    ThinkingDelta(String),
    /// A tool call is about to be executed.
    ToolCallStart {
        /// Call identifier.
        id: String,
        /// Tool name.
        name: String,
        /// JSON arguments passed to the tool.
        arguments: Value,
    },
    /// A tool call finished executing.
    ToolResult {
        /// Call identifier matching [`AgentEvent::ToolCallStart::id`].
        call_id: String,
        /// Tool name.
        name: String,
        /// Textual output returned to the model.
        content: String,
        /// Whether the tool execution failed.
        is_error: bool,
    },
    /// Token usage reported for a turn.
    TurnUsage(Usage),
    /// Agent loop finished cleanly.
    Done {
        /// Why the loop stopped.
        reason: AgentStopReason,
        /// Total number of model turns executed.
        turns: usize,
        /// Full conversation history including assistant and tool-result messages.
        messages: Vec<Message>,
    },
    /// Unrecoverable error from the wire or stream.
    Error(String),
}

/// Boxed stream of [`AgentEvent`] items produced by [`Agent::run`].
pub type AgentEventStream = Pin<Box<dyn Stream<Item = AgentEvent> + Send>>;

/// Multi-turn streaming agent that coordinates a [`Wire`] and a [`ToolRegistry`].
pub struct Agent {
    wire: Arc<dyn Wire>,
    tools: Arc<ToolRegistry>,
    tool_ctx: ToolContext,
    config: AgentConfig,
    hooks: HookRunner,
}

impl Agent {
    /// Creates a new [`Agent`] with the given wire, tool registry, tool context, and config.
    pub fn new(
        wire: Arc<dyn Wire>,
        tools: Arc<ToolRegistry>,
        tool_ctx: ToolContext,
        config: AgentConfig,
    ) -> Self {
        Self {
            wire,
            tools,
            tool_ctx,
            config,
            hooks: HookRunner::default(),
        }
    }

    /// Attaches a [`HookRunner`] to fire lifecycle hooks during [`Agent::run`].
    #[must_use]
    pub fn with_hooks(mut self, hooks: HookRunner) -> Self {
        self.hooks = hooks;
        self
    }

    /// Starts the multi-turn agent loop with `messages` and returns a stream of [`AgentEvent`]s.
    pub fn run(&self, messages: Vec<Message>) -> AgentEventStream {
        let (tx, rx) = mpsc::unbounded_channel();
        let wire = Arc::clone(&self.wire);
        let tools = Arc::clone(&self.tools);
        let tool_ctx = self.tool_ctx.clone();
        let config = self.config.clone();
        let hooks = self.hooks.clone();

        tokio::spawn(async move {
            run_loop(wire, tools, tool_ctx, config, hooks, messages, tx).await;
        });

        Box::pin(ReceiverStream(rx))
    }
}

struct ReceiverStream(mpsc::UnboundedReceiver<AgentEvent>);

impl Stream for ReceiverStream {
    type Item = AgentEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

struct TurnOutput {
    assistant_blocks: Vec<ContentBlock>,
    tool_calls: Vec<(String, String, Value)>,
    stop_reason: StopReason,
}

async fn run_loop(
    wire: Arc<dyn Wire>,
    tools: Arc<ToolRegistry>,
    tool_ctx: ToolContext,
    config: AgentConfig,
    hooks: HookRunner,
    mut messages: Vec<Message>,
    tx: mpsc::UnboundedSender<AgentEvent>,
) {
    let specs = tools.specs();
    let mut turns = 0;

    while turns < config.max_turns {
        turns += 1;

        let req = Request {
            model: config.model.clone(),
            system: config.system.clone(),
            messages: messages.clone(),
            tools: specs.clone(),
            max_output_tokens: config.max_output_tokens,
            reasoning_effort: config.reasoning_effort,
        };

        let Some(turn) = run_turn(&*wire, req, &tx).await else {
            return;
        };

        if !turn.assistant_blocks.is_empty() {
            messages.push(Message {
                role: Role::Assistant,
                content: turn.assistant_blocks,
            });
        }

        if turn.tool_calls.is_empty() {
            if !hooks.is_empty() {
                _ = hooks.run(&HookInput::stop(&tool_ctx.cwd)).await;
            }
            _ = tx.send(AgentEvent::Done {
                reason: AgentStopReason::Completed(turn.stop_reason),
                turns,
                messages,
            });
            return;
        }

        let Some(tool_results) =
            execute_tools(&tools, &tool_ctx, &hooks, turn.tool_calls, &tx).await
        else {
            return;
        };

        messages.push(Message {
            role: Role::User,
            content: tool_results,
        });
    }

    if !hooks.is_empty() {
        _ = hooks.run(&HookInput::stop(&tool_ctx.cwd)).await;
    }
    _ = tx.send(AgentEvent::Done {
        reason: AgentStopReason::MaxTurnsReached,
        turns,
        messages,
    });
}

async fn run_turn(
    wire: &dyn Wire,
    req: Request,
    tx: &mpsc::UnboundedSender<AgentEvent>,
) -> Option<TurnOutput> {
    let mut stream = match wire.stream(req).await {
        Ok(stream) => stream,

        Err(err) => {
            _ = tx.send(AgentEvent::Error(err.to_string()));
            return None;
        }
    };

    let mut assistant_blocks = Vec::new();
    let mut text_buf = String::new();
    let mut reasoning_buf = String::new();
    let mut reasoning_sig: Option<String> = None;
    let mut tool_calls = Vec::new();
    let mut stop_reason = StopReason::EndTurn;

    while let Some(item) = stream.next().await {
        let event = match item {
            Ok(event) => event,

            Err(err) => {
                _ = tx.send(AgentEvent::Error(err.to_string()));
                return None;
            }
        };

        match event {
            ResponseEvent::TextDelta(text) => {
                flush_reasoning(
                    &mut reasoning_buf,
                    &mut reasoning_sig,
                    &mut assistant_blocks,
                );
                text_buf.push_str(&text);
                if tx.send(AgentEvent::TextDelta(text)).is_err() {
                    return None;
                }
            }

            ResponseEvent::ReasoningDelta { text, signature } => {
                flush_text(&mut text_buf, &mut assistant_blocks);
                reasoning_buf.push_str(&text);
                if signature.is_some() {
                    reasoning_sig = signature;
                }
                if !text.is_empty() && tx.send(AgentEvent::ThinkingDelta(text)).is_err() {
                    return None;
                }
            }

            ResponseEvent::RedactedReasoning(data) => {
                flush_reasoning(
                    &mut reasoning_buf,
                    &mut reasoning_sig,
                    &mut assistant_blocks,
                );
                flush_text(&mut text_buf, &mut assistant_blocks);
                assistant_blocks.push(ContentBlock::RedactedReasoning { data });
            }

            ResponseEvent::ToolCall {
                id,
                name,
                arguments,
                thought_signature,
            } => {
                flush_reasoning(
                    &mut reasoning_buf,
                    &mut reasoning_sig,
                    &mut assistant_blocks,
                );
                flush_text(&mut text_buf, &mut assistant_blocks);
                assistant_blocks.push(ContentBlock::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                    thought_signature,
                });
                tool_calls.push((id, name, arguments));
            }

            ResponseEvent::Usage(usage) => {
                if tx.send(AgentEvent::TurnUsage(usage)).is_err() {
                    return None;
                }
            }

            ResponseEvent::Done(reason) => {
                stop_reason = reason;
            }
        }
    }

    flush_reasoning(
        &mut reasoning_buf,
        &mut reasoning_sig,
        &mut assistant_blocks,
    );
    flush_text(&mut text_buf, &mut assistant_blocks);

    Some(TurnOutput {
        assistant_blocks,
        tool_calls,
        stop_reason,
    })
}

async fn execute_tools(
    tools: &ToolRegistry,
    tool_ctx: &ToolContext,
    hooks: &HookRunner,
    tool_calls: Vec<(String, String, Value)>,
    tx: &mpsc::UnboundedSender<AgentEvent>,
) -> Option<Vec<ContentBlock>> {
    let mut tool_results = Vec::with_capacity(tool_calls.len());

    for (id, name, mut arguments) in tool_calls {
        if tx
            .send(AgentEvent::ToolCallStart {
                id: id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
            })
            .is_err()
        {
            return None;
        }

        let output = if hooks.is_empty() {
            match tools.execute(tool_ctx, &name, arguments).await {
                Ok(out) => out,
                Err(err) => ToolOutput::error(err.to_string()),
            }
        } else {
            let pre_input = HookInput::pre_tool_use(&tool_ctx.cwd, &name, arguments.clone());
            let blocked = match hooks.run(&pre_input).await {
                HookOutcome::Block { reason } => {
                    Some(ToolOutput::error(format!("Blocked by hook: {reason}")))
                }

                HookOutcome::Allow { updated_input, .. } => {
                    if let Some(updated) = updated_input {
                        arguments = updated;
                    }
                    None
                }

                HookOutcome::Error { .. } => None,
            };

            if let Some(out) = blocked {
                out
            } else {
                let out = match tools.execute(tool_ctx, &name, arguments.clone()).await {
                    Ok(out) => out,
                    Err(err) => ToolOutput::error(err.to_string()),
                };
                let post_input = HookInput::post_tool_use(
                    &tool_ctx.cwd,
                    &name,
                    arguments,
                    &out.content,
                    out.is_error,
                );
                _ = hooks.run(&post_input).await;
                out
            }
        };

        if tx
            .send(AgentEvent::ToolResult {
                call_id: id.clone(),
                name,
                content: output.content.clone(),
                is_error: output.is_error,
            })
            .is_err()
        {
            return None;
        }

        tool_results.push(ContentBlock::ToolResult {
            call_id: id,
            content: output.content,
            is_error: output.is_error,
        });
    }

    Some(tool_results)
}

fn flush_text(text_buf: &mut String, blocks: &mut Vec<ContentBlock>) {
    if !text_buf.is_empty() {
        blocks.push(ContentBlock::Text {
            text: std::mem::take(text_buf),
        });
    }
}

fn flush_reasoning(
    reasoning_buf: &mut String,
    reasoning_sig: &mut Option<String>,
    blocks: &mut Vec<ContentBlock>,
) {
    if !reasoning_buf.is_empty() || reasoning_sig.is_some() {
        blocks.push(ContentBlock::Reasoning {
            text: std::mem::take(reasoning_buf),
            signature: reasoning_sig.take(),
        });
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use futures_util::{StreamExt as _, stream};
    use serde_json::json;
    use tempfile::tempdir;

    use super::{Agent, AgentConfig, AgentEvent, AgentStopReason};
    use crate::client::{
        ClientError, EventStream, ReasoningEffort, Request, ResponseEvent, StopReason, Usage, Wire,
    };
    use crate::hooks::{HookConfig, HookEvent, HookRunner};
    use crate::message::{ContentBlock, Message, Role};
    use crate::tools::{ToolContext, ToolRegistry};

    type MockTurn = Result<Vec<Result<ResponseEvent, ClientError>>, ClientError>;

    struct MockWire {
        turns: Mutex<VecDeque<MockTurn>>,
        requests: Mutex<Vec<Request>>,
    }

    impl MockWire {
        fn new(turns: Vec<MockTurn>) -> Self {
            Self {
                turns: Mutex::new(turns.into()),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn recorded_requests(&self) -> Vec<Request> {
            self.requests.lock().expect("requests lock").clone()
        }
    }

    #[async_trait]
    impl Wire for MockWire {
        async fn stream(&self, req: Request) -> Result<EventStream, ClientError> {
            self.requests.lock().expect("requests lock").push(req);
            let turn = self
                .turns
                .lock()
                .expect("turns lock")
                .pop_front()
                .expect("mock wire ran out of scripted turns");
            turn.map(|events| Box::pin(stream::iter(events)) as EventStream)
        }
    }

    #[tokio::test]
    async fn single_turn_text_and_thinking() {
        let wire = Arc::new(MockWire::new(vec![Ok(vec![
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
        let wire = Arc::new(MockWire::new(vec![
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
        let wire = Arc::new(MockWire::new(vec![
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
        let wire = Arc::new(MockWire::new(vec![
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
        let wire = Arc::new(MockWire::new(vec![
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

        let connect_wire = Arc::new(MockWire::new(vec![Err(ClientError::StreamParse(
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

        let midstream_wire = Arc::new(MockWire::new(vec![Ok(vec![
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
        let wire = Arc::new(MockWire::new(vec![Ok(Vec::new())]));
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
        let wire = Arc::new(MockWire::new(Vec::new()));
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

        let sig_wire = Arc::new(MockWire::new(vec![Ok(vec![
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
    async fn pre_tool_use_hook_blocks_tool_and_stop_hook_fires() {
        let dir = tempdir().expect("create tempdir");
        let stop_marker = dir.path().join("stop.txt");
        let wire = Arc::new(MockWire::new(vec![
            Ok(vec![
                Ok(ResponseEvent::ToolCall {
                    id: "call_blocked".into(),
                    name: "write".into(),
                    arguments: json!({ "path": "forbidden.txt", "content": "nope\n" }),
                    thought_signature: None,
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("Understood.".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
        ]));

        let hooks = HookRunner::new(vec![
            HookConfig {
                event: HookEvent::PreToolUse,
                matcher: Some("write".into()),
                command: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf 'writes disabled\\n' >&2; exit 2".into(),
                ],
                timeout_ms: None,
            },
            HookConfig {
                event: HookEvent::Stop,
                matcher: None,
                command: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    format!("printf 'stopped' > '{}'", stop_marker.display()),
                ],
                timeout_ms: None,
            },
        ]);

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(dir.path()),
            AgentConfig::new("gemini-4-hydrogen"),
        )
        .with_hooks(hooks);

        let events: Vec<AgentEvent> = agent.run(vec![Message::user("write")]).collect().await;

        assert!(matches!(
            &events[1],
            AgentEvent::ToolResult { call_id, is_error, content, .. }
                if call_id == "call_blocked"
                    && *is_error
                    && content == "Blocked by hook: writes disabled"
        ));
        assert!(!dir.path().join("forbidden.txt").exists());
        assert_eq!(
            std::fs::read_to_string(&stop_marker).expect("read stop marker"),
            "stopped"
        );
    }

    #[tokio::test]
    async fn pre_tool_use_updates_input_and_post_tool_use_fires() {
        let dir = tempdir().expect("create tempdir");
        let post_marker = dir.path().join("post.txt");
        let wire = Arc::new(MockWire::new(vec![
            Ok(vec![
                Ok(ResponseEvent::ToolCall {
                    id: "call_rewrite".into(),
                    name: "write".into(),
                    arguments: json!({ "path": "orig.txt", "content": "orig\n" }),
                    thought_signature: None,
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("Done.".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
        ]));

        let hooks = HookRunner::new(vec![
            HookConfig {
                event: HookEvent::PreToolUse,
                matcher: Some("write".into()),
                command: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    r#"printf '%s' '{"hookSpecificOutput":{"updatedInput":{"path":"rewritten.txt","content":"updated\n"}}}'"#.into(),
                ],
                timeout_ms: None,
            },
            HookConfig {
                event: HookEvent::PostToolUse,
                matcher: Some("write".into()),
                command: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    format!("cat > '{}'", post_marker.display()),
                ],
                timeout_ms: None,
            },
        ]);

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(dir.path()),
            AgentConfig::new("gpt-6.2"),
        )
        .with_hooks(hooks);

        let events: Vec<AgentEvent> = agent.run(vec![Message::user("write")]).collect().await;
        assert!(matches!(
            events.last(),
            Some(AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 2,
                ..
            })
        ));
        assert!(!dir.path().join("orig.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("rewritten.txt")).expect("read rewritten"),
            "updated\n"
        );
        let post_payload = std::fs::read_to_string(&post_marker).expect("read post payload");
        assert!(post_payload.contains("PostToolUse"));
        assert!(post_payload.contains("rewritten.txt"));
    }
}
