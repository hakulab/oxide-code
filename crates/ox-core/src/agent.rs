//! Multi-turn streaming agent loop coordinating a [`Wire`] and [`ToolRegistry`].

use std::collections::HashSet;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use async_trait::async_trait;
use futures_util::{Stream, StreamExt as _};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::client::{ReasoningEffort, Request, ResponseEvent, StopReason, Usage, Wire};
use crate::hooks::{HookInput, HookOutcome, HookRunner, PermissionDecision};
use crate::message::{ContentBlock, Message, Role};
use crate::skills::SkillRegistry;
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

/// Fallback permission handler consulted when [`HookEvent::PermissionRequest`] hooks ask for
/// approval or render no decision.
///
/// [`HookEvent::PermissionRequest`]: crate::hooks::HookEvent::PermissionRequest
#[async_trait]
pub trait PermissionHandler: Send + Sync {
    /// Decides whether `tool_name` with `arguments` may execute.
    async fn check(
        &self,
        tool_name: &str,
        arguments: &Value,
        reason: Option<&str>,
    ) -> PermissionDecision;
}

/// Multi-turn streaming agent that coordinates a [`Wire`] and a [`ToolRegistry`].
pub struct Agent {
    wire: Arc<dyn Wire>,
    tools: Arc<ToolRegistry>,
    tool_ctx: ToolContext,
    config: AgentConfig,
    hooks: HookRunner,
    skills: Arc<SkillRegistry>,
    permission_handler: Option<Arc<dyn PermissionHandler>>,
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
            skills: Arc::new(SkillRegistry::new()),
            permission_handler: None,
        }
    }

    /// Attaches a [`HookRunner`] to fire lifecycle hooks during [`Agent::run`].
    #[must_use]
    pub fn with_hooks(mut self, hooks: HookRunner) -> Self {
        self.hooks = hooks;
        self
    }

    /// Attaches a [`SkillRegistry`] for automatic session-start and matcher-driven skill loading.
    #[must_use]
    pub fn with_skills(mut self, skills: Arc<SkillRegistry>) -> Self {
        self.skills = skills;
        self
    }

    /// Attaches a fallback [`PermissionHandler`] consulted after `PermissionRequest` hooks.
    #[must_use]
    pub fn with_permission_handler(mut self, handler: Arc<dyn PermissionHandler>) -> Self {
        self.permission_handler = Some(handler);
        self
    }

    /// Fires [`HookEvent::PreCompact`](crate::hooks::HookEvent::PreCompact) hooks and returns any
    /// injected compaction guidance.
    pub async fn run_pre_compact_hooks(&self) -> Option<String> {
        if self.hooks.is_empty() {
            return None;
        }
        match self
            .hooks
            .run(&HookInput::pre_compact(&self.tool_ctx.cwd))
            .await
        {
            HookOutcome::Allow { system_message, .. } => system_message,
            HookOutcome::Block { .. } | HookOutcome::Error { .. } => None,
        }
    }

    /// Starts the multi-turn agent loop with `messages` and returns a stream of [`AgentEvent`]s.
    pub fn run(&self, messages: Vec<Message>) -> AgentEventStream {
        let (tx, rx) = mpsc::unbounded_channel();
        let ctx = RunContext {
            wire: Arc::clone(&self.wire),
            tools: Arc::clone(&self.tools),
            tool_ctx: self.tool_ctx.clone(),
            hooks: self.hooks.clone(),
            skills: Arc::clone(&self.skills),
            permission_handler: self.permission_handler.clone(),
            tx,
        };
        let config = self.config.clone();

        tokio::spawn(async move {
            run_loop(ctx, config, messages).await;
        });

        Box::pin(ReceiverStream(rx))
    }
}

struct RunContext {
    wire: Arc<dyn Wire>,
    tools: Arc<ToolRegistry>,
    tool_ctx: ToolContext,
    hooks: HookRunner,
    skills: Arc<SkillRegistry>,
    permission_handler: Option<Arc<dyn PermissionHandler>>,
    tx: mpsc::UnboundedSender<AgentEvent>,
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

async fn run_loop(ctx: RunContext, mut config: AgentConfig, mut messages: Vec<Message>) {
    let specs = ctx.tools.specs();
    let mut turns = 0;
    let mut loaded_skills = HashSet::new();

    inject_always_active_skills(&ctx.skills, &mut config.system, &mut loaded_skills);

    if !run_session_start_hooks(&ctx, &mut config, &mut messages).await {
        return;
    }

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

        let Some(turn) = run_turn(&*ctx.wire, req, &ctx.tx).await else {
            if !ctx.hooks.is_empty() {
                _ = ctx
                    .hooks
                    .run(&HookInput::session_end(&ctx.tool_ctx.cwd))
                    .await;
            }
            return;
        };

        if !turn.assistant_blocks.is_empty() {
            messages.push(Message {
                role: Role::Assistant,
                content: turn.assistant_blocks,
            });
        }

        if !ctx.hooks.is_empty() {
            _ = ctx
                .hooks
                .run(&HookInput::turn_end(&ctx.tool_ctx.cwd, turns))
                .await;
        }

        if turn.tool_calls.is_empty() {
            if !ctx.hooks.is_empty() {
                _ = ctx.hooks.run(&HookInput::stop(&ctx.tool_ctx.cwd)).await;
                _ = ctx
                    .hooks
                    .run(&HookInput::session_end(&ctx.tool_ctx.cwd))
                    .await;
            }
            _ = ctx.tx.send(AgentEvent::Done {
                reason: AgentStopReason::Completed(turn.stop_reason),
                turns,
                messages,
            });
            return;
        }

        let Some(tool_results) = execute_tools(&ctx, &mut loaded_skills, turn.tool_calls).await
        else {
            if !ctx.hooks.is_empty() {
                _ = ctx
                    .hooks
                    .run(&HookInput::session_end(&ctx.tool_ctx.cwd))
                    .await;
            }
            return;
        };

        messages.push(Message {
            role: Role::User,
            content: tool_results,
        });
    }

    if !ctx.hooks.is_empty() {
        _ = ctx.hooks.run(&HookInput::stop(&ctx.tool_ctx.cwd)).await;
        _ = ctx
            .hooks
            .run(&HookInput::session_end(&ctx.tool_ctx.cwd))
            .await;
    }
    _ = ctx.tx.send(AgentEvent::Done {
        reason: AgentStopReason::MaxTurnsReached,
        turns,
        messages,
    });
}

fn inject_always_active_skills(
    skills: &SkillRegistry,
    system: &mut Option<String>,
    loaded_skills: &mut HashSet<String>,
) {
    for skill in skills.always_active() {
        if let Ok(body) = skills.load_body(&skill.name) {
            let formatted = format_loaded_skill(&skill.name, &body);
            append_system_context(system, &formatted);
            loaded_skills.insert(skill.name.clone());
        }
    }
}

async fn run_session_start_hooks(
    ctx: &RunContext,
    config: &mut AgentConfig,
    messages: &mut [Message],
) -> bool {
    if ctx.hooks.is_empty() {
        return true;
    }

    if let HookOutcome::Allow {
        system_message: Some(msg),
        ..
    } = ctx
        .hooks
        .run(&HookInput::session_start(&ctx.tool_ctx.cwd))
        .await
    {
        append_system_context(&mut config.system, &msg);
    }

    if let Some(prompt) = last_user_prompt(messages) {
        match ctx
            .hooks
            .run(&HookInput::user_prompt_submit(&ctx.tool_ctx.cwd, prompt))
            .await
        {
            HookOutcome::Block { reason } => {
                _ = ctx
                    .hooks
                    .run(&HookInput::session_end(&ctx.tool_ctx.cwd))
                    .await;
                _ = ctx
                    .tx
                    .send(AgentEvent::Error(format!("Blocked by hook: {reason}")));
                return false;
            }

            HookOutcome::Allow {
                system_message: Some(msg),
                ..
            } => {
                if let Some(user_msg) = messages.iter_mut().rev().find(|m| m.role == Role::User) {
                    user_msg.content.push(ContentBlock::Text { text: msg });
                }
            }

            HookOutcome::Allow {
                system_message: None,
                ..
            }
            | HookOutcome::Error { .. } => {}
        }
    }

    true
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
    ctx: &RunContext,
    loaded_skills: &mut HashSet<String>,
    tool_calls: Vec<(String, String, Value)>,
) -> Option<Vec<ContentBlock>> {
    let mut tool_results = Vec::with_capacity(tool_calls.len());

    for (id, name, mut arguments) in tool_calls {
        if ctx
            .tx
            .send(AgentEvent::ToolCallStart {
                id: id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
            })
            .is_err()
        {
            return None;
        }

        let (blocked, pre_context) = run_pre_tool_hooks(ctx, &name, &mut arguments).await;
        let blocked = match blocked {
            Some(out) => Some(out),
            None => check_tool_permission(ctx, &name, &arguments).await,
        };

        let output = if let Some(out) = blocked {
            out
        } else {
            let injected_skills =
                collect_matching_skills(&ctx.skills, loaded_skills, &name, &arguments);

            let mut out = match ctx
                .tools
                .execute(&ctx.tool_ctx, &name, arguments.clone())
                .await
            {
                Ok(out) => out,
                Err(err) => ToolOutput::error(err.to_string()),
            };
            record_explicit_skill_load(loaded_skills, &name, &arguments, out.is_error);

            let post_context = if ctx.hooks.is_empty() {
                None
            } else {
                let post_input = HookInput::post_tool_use(
                    &ctx.tool_ctx.cwd,
                    &name,
                    arguments,
                    &out.content,
                    out.is_error,
                );
                match ctx.hooks.run(&post_input).await {
                    HookOutcome::Allow { system_message, .. } => system_message,
                    HookOutcome::Block { .. } | HookOutcome::Error { .. } => None,
                }
            };

            if let Some(pre) = pre_context {
                append_tool_context(&mut out.content, &pre);
            }
            if let Some(post) = post_context {
                append_tool_context(&mut out.content, &post);
            }
            for skill_ctx in injected_skills {
                append_tool_context(&mut out.content, &skill_ctx);
            }
            out
        };

        if ctx
            .tx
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

async fn run_pre_tool_hooks(
    ctx: &RunContext,
    name: &str,
    arguments: &mut Value,
) -> (Option<ToolOutput>, Option<String>) {
    if ctx.hooks.is_empty() {
        return (None, None);
    }
    let pre_input = HookInput::pre_tool_use(&ctx.tool_ctx.cwd, name, arguments.clone());
    match ctx.hooks.run(&pre_input).await {
        HookOutcome::Block { reason } => (
            Some(ToolOutput::error(format!("Blocked by hook: {reason}"))),
            None,
        ),

        HookOutcome::Allow {
            system_message,
            updated_input,
        } => {
            if let Some(updated) = updated_input {
                *arguments = updated;
            }
            (None, system_message)
        }

        HookOutcome::Error { .. } => (None, None),
    }
}

async fn check_tool_permission(
    ctx: &RunContext,
    tool_name: &str,
    arguments: &Value,
) -> Option<ToolOutput> {
    let hook_decision = if ctx.hooks.is_empty() {
        None
    } else {
        let perm_input =
            HookInput::permission_request(&ctx.tool_ctx.cwd, tool_name, arguments.clone(), None);
        ctx.hooks.evaluate_permission(&perm_input).await
    };

    let (decision, reason) = match hook_decision {
        Some(outcome) => (Some(outcome.decision), outcome.reason),
        None => (None, None),
    };

    match decision {
        Some(PermissionDecision::Allow) => None,

        Some(PermissionDecision::Deny) => {
            let msg = match reason {
                Some(r) => format!("Permission denied: {r}"),
                None => "Permission denied".to_owned(),
            };
            Some(ToolOutput::error(msg))
        }

        Some(PermissionDecision::Ask) | None => {
            let Some(handler) = &ctx.permission_handler else {
                if decision == Some(PermissionDecision::Ask) {
                    let msg = match reason {
                        Some(r) => format!("Permission denied: approval required ({r})"),
                        None => "Permission denied: approval required".to_owned(),
                    };
                    return Some(ToolOutput::error(msg));
                }
                return None;
            };
            match handler.check(tool_name, arguments, reason.as_deref()).await {
                PermissionDecision::Allow => None,
                PermissionDecision::Deny => Some(ToolOutput::error("Permission denied")),
                PermissionDecision::Ask => {
                    Some(ToolOutput::error("Permission denied: approval required"))
                }
            }
        }
    }
}

fn append_system_context(system: &mut Option<String>, ctx: &str) {
    match system {
        Some(existing) if !existing.is_empty() => {
            existing.push_str("\n\n");
            existing.push_str(ctx);
        }

        _ => *system = Some(ctx.to_owned()),
    }
}

fn append_tool_context(content: &mut String, ctx: &str) {
    if !content.is_empty() {
        content.push_str("\n\n");
    }
    content.push_str(ctx);
}

fn record_explicit_skill_load(
    loaded_skills: &mut HashSet<String>,
    tool_name: &str,
    arguments: &Value,
    is_error: bool,
) {
    if tool_name == "load_skill"
        && !is_error
        && let Some(loaded_name) = arguments
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    {
        loaded_skills.insert(loaded_name.to_owned());
    }
}

fn collect_matching_skills(
    skills: &SkillRegistry,
    loaded_skills: &mut HashSet<String>,
    tool_name: &str,
    arguments: &Value,
) -> Vec<String> {
    if skills.is_empty() {
        return Vec::new();
    }

    let file_path = extract_file_path(arguments);
    let mut injected = Vec::new();
    for skill in skills.matching_skills(tool_name, file_path) {
        if loaded_skills.contains(&skill.name) {
            continue;
        }
        if let Ok(body) = skills.load_body(&skill.name) {
            loaded_skills.insert(skill.name.clone());
            injected.push(format_loaded_skill(&skill.name, &body));
        }
    }
    injected
}

fn extract_file_path(arguments: &Value) -> Option<&str> {
    arguments
        .get("path")
        .and_then(Value::as_str)
        .or_else(|| arguments.get("file_path").and_then(Value::as_str))
}

fn format_loaded_skill(name: &str, body: &str) -> String {
    format!("<skill name=\"{name}\">\n{}\n</skill>", body.trim_end())
}

fn last_user_prompt(messages: &[Message]) -> Option<String> {
    let user_msg = messages.iter().rev().find(|m| m.role == Role::User)?;
    let parts: Vec<&str> = user_msg
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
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
    use serde_json::{Value, json};
    use tempfile::tempdir;

    use super::{Agent, AgentConfig, AgentEvent, AgentStopReason, PermissionHandler};
    use crate::client::{
        ClientError, EventStream, ReasoningEffort, Request, ResponseEvent, StopReason, Usage, Wire,
    };
    use crate::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner, PermissionDecision};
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
                on_error: HookErrorPolicy::default(),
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
                on_error: HookErrorPolicy::default(),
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
                on_error: HookErrorPolicy::default(),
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
                on_error: HookErrorPolicy::default(),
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

    fn sh_hook(event: HookEvent, matcher: Option<&str>, script: impl Into<String>) -> HookConfig {
        HookConfig {
            event,
            matcher: matcher.map(str::to_owned),
            command: vec!["/bin/sh".into(), "-c".into(), script.into()],
            timeout_ms: None,
            on_error: HookErrorPolicy::default(),
        }
    }

    #[tokio::test]
    async fn lifecycle_hooks_fire_and_inject_context() {
        let dir = tempdir().expect("create tempdir");
        let log_file = dir.path().join("events.log");
        let wire = Arc::new(MockWire::new(vec![
            Ok(vec![
                Ok(ResponseEvent::ToolCall {
                    id: "call_ctx".into(),
                    name: "write".into(),
                    arguments: json!({ "path": "note.txt", "content": "hi\n" }),
                    thought_signature: None,
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("All set.".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
        ]));

        let hooks = HookRunner::new(vec![
            sh_hook(
                HookEvent::SessionStart,
                None,
                format!(
                    r#"echo SessionStart >> '{}'; printf '%s' '{{"systemMessage":"session-ctx"}}'"#,
                    log_file.display()
                ),
            ),
            sh_hook(
                HookEvent::UserPromptSubmit,
                None,
                format!(
                    r#"echo UserPromptSubmit >> '{}'; printf '%s' '{{"hookSpecificOutput":{{"additionalContext":"prompt-ctx"}}}}'"#,
                    log_file.display()
                ),
            ),
            sh_hook(
                HookEvent::PreToolUse,
                Some("wri*"),
                r#"printf '%s' '{"systemMessage":"pre-ctx"}'"#,
            ),
            sh_hook(
                HookEvent::PostToolUse,
                Some("wri*"),
                r#"printf '%s' '{"hookSpecificOutput":{"additionalContext":"post-ctx"}}'"#,
            ),
            sh_hook(
                HookEvent::TurnEnd,
                None,
                format!("echo TurnEnd >> '{}'", log_file.display()),
            ),
            sh_hook(
                HookEvent::SessionEnd,
                None,
                format!("echo SessionEnd >> '{}'", log_file.display()),
            ),
        ]);

        let mut cfg = AgentConfig::new("claude-sonnet-5-5");
        cfg.system = Some("base-system".into());
        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(dir.path()),
            cfg,
        )
        .with_hooks(hooks);

        let events: Vec<AgentEvent> = agent.run(vec![Message::user("write note")]).collect().await;

        assert!(matches!(
            &events[1],
            AgentEvent::ToolResult { content, is_error, .. }
                if !*is_error && content.contains("pre-ctx") && content.contains("post-ctx")
        ));

        let recorded = wire.recorded_requests();
        assert_eq!(
            recorded[0].system.as_deref(),
            Some("base-system\n\nsession-ctx")
        );
        assert!(recorded[0].messages[0].content.iter().any(|b| matches!(
            b,
            ContentBlock::Text { text } if text == "prompt-ctx"
        )));

        let log = std::fs::read_to_string(&log_file).expect("read lifecycle log");
        assert_eq!(
            log.lines().collect::<Vec<_>>(),
            vec![
                "SessionStart",
                "UserPromptSubmit",
                "TurnEnd",
                "TurnEnd",
                "SessionEnd"
            ]
        );
    }

    #[tokio::test]
    async fn user_prompt_submit_blocks_run_and_fires_session_end() {
        let dir = tempdir().expect("create tempdir");
        let end_marker = dir.path().join("ended.txt");
        let wire = Arc::new(MockWire::new(Vec::new()));

        let hooks = HookRunner::new(vec![
            HookConfig {
                event: HookEvent::UserPromptSubmit,
                matcher: None,
                command: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf 'disallowed prompt\\n' >&2; exit 1".into(),
                ],
                timeout_ms: None,
                on_error: HookErrorPolicy::Block,
            },
            HookConfig {
                event: HookEvent::SessionEnd,
                matcher: None,
                command: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    format!("printf 'ended' > '{}'", end_marker.display()),
                ],
                timeout_ms: None,
                on_error: HookErrorPolicy::default(),
            },
        ]);

        let agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(dir.path()),
            AgentConfig::new("gemini-4-hydrogen"),
        )
        .with_hooks(hooks);

        let events: Vec<AgentEvent> = agent.run(vec![Message::user("secret")]).collect().await;
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            AgentEvent::Error(msg) if msg.contains("Blocked by hook:") && msg.contains("disallowed prompt")
        ));
        assert_eq!(wire.recorded_requests().len(), 0);
        assert_eq!(
            std::fs::read_to_string(&end_marker).expect("read end marker"),
            "ended"
        );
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

        let wire = Arc::new(MockWire::new(vec![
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
        assert!(system.contains("<skill name=\"always-policy\">"));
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
        assert!(tool_results[1].contains("<skill name=\"read-tool\">"));
        assert!(tool_results[1].contains("Inspect context around matches."));
        assert!(tool_results[1].contains("<skill name=\"rust-files\">"));
        assert!(tool_results[1].contains("Follow clippy lints."));
        assert!(!tool_results[1].contains("always-policy"));
        assert!(!tool_results[1].contains("manual-first"));

        // Second read does not re-inject already loaded skills.
        assert!(!tool_results[2].contains("<skill name="));
    }

    struct FixedPermissionHandler(PermissionDecision);

    #[async_trait]
    impl PermissionHandler for FixedPermissionHandler {
        async fn check(
            &self,
            _tool_name: &str,
            _arguments: &Value,
            _reason: Option<&str>,
        ) -> PermissionDecision {
            self.0
        }
    }

    fn permission_hook_runner(matcher: &str, script: &str) -> HookRunner {
        HookRunner::new(vec![HookConfig {
            event: HookEvent::PermissionRequest,
            matcher: Some(matcher.into()),
            command: vec!["/bin/sh".into(), "-c".into(), script.into()],
            timeout_ms: None,
            on_error: HookErrorPolicy::default(),
        }])
    }

    fn single_read_tool_wire() -> Arc<dyn Wire> {
        Arc::new(MockWire::new(vec![
            Ok(vec![
                Ok(ResponseEvent::ToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    arguments: json!({ "path": "note.txt" }),
                    thought_signature: None,
                }),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("ok".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
        ]))
    }

    #[tokio::test]
    async fn permission_request_hook_and_fallback_handler_gate_tool_calls() {
        let dir = tempdir().expect("create tempdir");
        std::fs::write(dir.path().join("note.txt"), "hello").expect("write note");
        let registry = Arc::new(ToolRegistry::with_defaults());

        let allow = r#"printf '{"hookSpecificOutput":{"permissionDecision":"allow"}}'"#;
        let deny = r#"printf '{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"disallowed"}}'"#;
        let ask = r#"printf '{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"check"}}'"#;

        let cases = [
            (
                "hook deny overrides fallback allow",
                Some(("read", deny)),
                Some(PermissionDecision::Allow),
                true,
                "Permission denied: disallowed",
            ),
            (
                "hook allow short-circuits fallback deny",
                Some(("read", allow)),
                Some(PermissionDecision::Deny),
                false,
                "hello",
            ),
            (
                "hook ask with fallback allow",
                Some(("*", ask)),
                Some(PermissionDecision::Allow),
                false,
                "hello",
            ),
            (
                "hook ask with fallback deny",
                Some(("*", ask)),
                Some(PermissionDecision::Deny),
                true,
                "Permission denied",
            ),
            (
                "hook ask with fallback ask fails closed",
                Some(("*", ask)),
                Some(PermissionDecision::Ask),
                true,
                "approval required",
            ),
            (
                "hook ask without fallback fails closed",
                Some(("*", ask)),
                None,
                true,
                "approval required (check)",
            ),
            (
                "no hook with fallback allow",
                None,
                Some(PermissionDecision::Allow),
                false,
                "hello",
            ),
            (
                "no hook with fallback deny",
                None,
                Some(PermissionDecision::Deny),
                true,
                "Permission denied",
            ),
            (
                "no hook with fallback ask fails closed",
                None,
                Some(PermissionDecision::Ask),
                true,
                "approval required",
            ),
        ];

        for (label, hook, handler, expect_error, expect_substr) in cases {
            let mut agent = Agent::new(
                single_read_tool_wire(),
                Arc::clone(&registry),
                ToolContext::new(dir.path()),
                AgentConfig::new("claude-sonnet-5-5"),
            );
            if let Some((matcher, script)) = hook {
                agent = agent.with_hooks(permission_hook_runner(matcher, script));
            }
            if let Some(decision) = handler {
                agent = agent.with_permission_handler(Arc::new(FixedPermissionHandler(decision)));
            }

            let events: Vec<AgentEvent> = agent.run(vec![Message::user("hi")]).collect().await;
            assert!(
                events.iter().any(|e| matches!(
                    e,
                    AgentEvent::ToolResult { content, is_error, .. }
                    if *is_error == expect_error && content.contains(expect_substr)
                )),
                "case `{label}` expected is_error={expect_error} containing `{expect_substr}`"
            );
        }
    }

    #[tokio::test]
    async fn pre_compact_hook_returns_compaction_guidance() {
        let dir = tempdir().expect("create tempdir");
        let compact_hooks = HookRunner::new(vec![HookConfig {
            event: HookEvent::PreCompact,
            matcher: None,
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                r#"printf '{"systemMessage":"Keep error traces."}'"#.into(),
            ],
            timeout_ms: None,
            on_error: HookErrorPolicy::default(),
        }]);
        let agent = Agent::new(
            Arc::new(MockWire::new(Vec::new())) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::new()),
            ToolContext::new(dir.path()),
            AgentConfig::new("claude-sonnet-5-5"),
        )
        .with_hooks(compact_hooks);
        assert_eq!(
            agent.run_pre_compact_hooks().await.as_deref(),
            Some("Keep error traces.")
        );
    }
}
