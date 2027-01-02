//! Single-turn wire streaming and response accumulation for [`Agent`](super::Agent).

use std::collections::HashSet;
use std::time::Instant;

use futures_util::StreamExt as _;
use serde_json::{Map, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::AgentEvent;
use crate::cancelled_or_pending;
use crate::client::{Request, ResponseEvent, StopReason, Usage, Wire};
use crate::config::ProviderWire;
use crate::message::{ContentBlock, Message, Role};

pub(super) enum TurnResult {
    Completed(TurnOutput),
    Failed {
        duration_ms: u64,
        ttft_ms: Option<u64>,
    },
    Closed,
}

pub(super) struct TurnOutput {
    pub(super) assistant_blocks: Vec<ContentBlock>,
    pub(super) tool_calls: Vec<(String, String, Value)>,
    pub(super) stop_reason: StopReason,
    pub(super) usage: Option<Usage>,
    pub(super) duration_ms: u64,
    pub(super) ttft_ms: Option<u64>,
}

pub(super) async fn run_turn(
    wire: &dyn Wire,
    req: Request,
    tx: &mpsc::UnboundedSender<AgentEvent>,
    cancel: Option<&CancellationToken>,
) -> TurnResult {
    let started = Instant::now();
    let mut stream = tokio::select! {
        biased;
        () = cancelled_or_pending(cancel) => {
            return TurnResult::Completed(
                TurnAccumulator::new(started).finish(true, elapsed_ms(started)),
            );
        }
        res = wire.stream(req) => match res {
            Ok(stream) => stream,

            Err(err) => {
                _ = tx.send(AgentEvent::Error(err.to_string()));
                return TurnResult::Failed {
                    duration_ms: elapsed_ms(started),
                    ttft_ms: None,
                };
            }
        },
    };

    let mut acc = TurnAccumulator::new(started);
    let mut interrupted = false;

    loop {
        let item = tokio::select! {
            biased;
            () = cancelled_or_pending(cancel) => {
                interrupted = true;
                break;
            }
            next = stream.next() => match next {
                Some(item) => item,
                None => break,
            },
        };
        let event = match item {
            Ok(event) => event,

            Err(err) => {
                _ = tx.send(AgentEvent::Error(err.to_string()));
                return TurnResult::Failed {
                    duration_ms: elapsed_ms(started),
                    ttft_ms: acc.ttft_ms,
                };
            }
        };

        if !acc.apply_event(event, tx) {
            return TurnResult::Closed;
        }
    }

    if let Some(usage) = acc.usage
        && tx.send(AgentEvent::TurnUsage(usage)).is_err()
    {
        return TurnResult::Closed;
    }

    TurnResult::Completed(acc.finish(interrupted, elapsed_ms(started)))
}

struct TurnAccumulator {
    started: Instant,
    ttft_ms: Option<u64>,
    assistant_blocks: Vec<ContentBlock>,
    text_buf: String,
    text_citations: Vec<Value>,
    reasoning_buf: String,
    reasoning_sig: Option<String>,
    reasoning_wire: Option<ProviderWire>,
    tool_calls: Vec<(String, String, Value)>,
    stop_reason: StopReason,
    usage: Option<Usage>,
}

impl TurnAccumulator {
    fn new(started: Instant) -> Self {
        Self {
            started,
            ttft_ms: None,
            assistant_blocks: Vec::new(),
            text_buf: String::new(),
            text_citations: Vec::new(),
            reasoning_buf: String::new(),
            reasoning_sig: None,
            reasoning_wire: None,
            tool_calls: Vec::new(),
            stop_reason: StopReason::EndTurn,
            usage: None,
        }
    }

    fn apply_event(
        &mut self,
        event: ResponseEvent,
        tx: &mpsc::UnboundedSender<AgentEvent>,
    ) -> bool {
        match event {
            ResponseEvent::TextDelta(text) => {
                if !text.is_empty() {
                    self.record_first_token();
                }
                self.flush_reasoning();
                self.text_buf.push_str(&text);
                tx.send(AgentEvent::TextDelta(text)).is_ok()
            }

            ResponseEvent::ReasoningDelta {
                text,
                signature,
                wire,
            } => {
                if !text.is_empty() {
                    self.record_first_token();
                }
                self.flush_text();
                if self.reasoning_sig.is_some() {
                    self.flush_reasoning();
                }
                self.reasoning_buf.push_str(&text);
                if signature.is_some() {
                    self.reasoning_sig = signature;
                }
                if wire.is_some() {
                    self.reasoning_wire = wire;
                }
                text.is_empty() || tx.send(AgentEvent::ThinkingDelta(text)).is_ok()
            }

            ResponseEvent::RedactedReasoning { data, wire } => {
                self.flush_reasoning();
                self.flush_text();
                self.assistant_blocks
                    .push(ContentBlock::RedactedReasoning { data, wire });
                true
            }

            ResponseEvent::ToolCall {
                id,
                name,
                arguments,
                thought_signature,
                wire,
            } => {
                self.flush_reasoning();
                self.flush_text();
                self.assistant_blocks.push(ContentBlock::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                    thought_signature,
                    wire,
                });
                self.tool_calls.push((id, name, arguments));
                true
            }

            ResponseEvent::Citation(citation) => {
                self.push_citation(citation.clone());
                tx.send(AgentEvent::Citation(citation)).is_ok()
            }

            ResponseEvent::ServerToolUse {
                id,
                name,
                input,
                wire,
                extra,
            } => self.apply_server_tool_use(id, name, input, wire, extra, tx),

            ResponseEvent::ServerToolResult {
                tool_use_id,
                content,
                is_error,
                wire,
                extra,
            } => self.apply_server_tool_result(tool_use_id, content, is_error, wire, extra, tx),

            ResponseEvent::Usage(usage) => {
                self.usage = Some(usage);
                true
            }

            ResponseEvent::Done(reason) => {
                self.stop_reason = reason;
                true
            }
        }
    }

    fn apply_server_tool_use(
        &mut self,
        id: String,
        name: String,
        input: Value,
        wire: Option<ProviderWire>,
        extra: Map<String, Value>,
        tx: &mpsc::UnboundedSender<AgentEvent>,
    ) -> bool {
        self.record_first_token();
        self.flush_reasoning();
        self.flush_text();
        self.assistant_blocks.push(ContentBlock::ServerToolUse {
            id: id.clone(),
            name: name.clone(),
            input: input.clone(),
            wire,
            extra,
        });
        tx.send(AgentEvent::ServerToolUse { id, name, input })
            .is_ok()
    }

    fn apply_server_tool_result(
        &mut self,
        tool_use_id: String,
        content: Value,
        is_error: bool,
        wire: Option<ProviderWire>,
        extra: Map<String, Value>,
        tx: &mpsc::UnboundedSender<AgentEvent>,
    ) -> bool {
        self.flush_reasoning();
        self.flush_text();
        self.assistant_blocks.push(ContentBlock::ServerToolResult {
            tool_use_id: tool_use_id.clone(),
            content: content.clone(),
            is_error,
            wire,
            extra,
        });
        tx.send(AgentEvent::ServerToolResult {
            tool_use_id,
            content,
            is_error,
        })
        .is_ok()
    }

    fn push_citation(&mut self, citation: Value) {
        if self.text_buf.is_empty()
            && let Some(ContentBlock::Text { citations, .. }) = self.assistant_blocks.last_mut()
        {
            citations.push(citation);
        } else {
            self.text_citations.push(citation);
        }
    }

    fn finish(mut self, interrupted: bool, duration_ms: u64) -> TurnOutput {
        self.flush_reasoning();
        self.flush_text();

        if interrupted || self.stop_reason == StopReason::MaxTokens {
            self.assistant_blocks
                .retain(|block| !matches!(block, ContentBlock::ToolCall { .. }));
            self.tool_calls.clear();
            strip_unfinished_server_tool_uses_in_blocks(&mut self.assistant_blocks);
        }

        TurnOutput {
            assistant_blocks: self.assistant_blocks,
            tool_calls: self.tool_calls,
            stop_reason: self.stop_reason,
            usage: self.usage,
            duration_ms,
            ttft_ms: self.ttft_ms,
        }
    }

    fn record_first_token(&mut self) {
        if self.ttft_ms.is_none() {
            self.ttft_ms = Some(elapsed_ms(self.started));
        }
    }

    fn flush_reasoning(&mut self) {
        if !self.reasoning_buf.is_empty() || self.reasoning_sig.is_some() {
            self.assistant_blocks.push(ContentBlock::Reasoning {
                text: std::mem::take(&mut self.reasoning_buf),
                signature: self.reasoning_sig.take(),
                wire: self.reasoning_wire.take(),
            });
        }
    }

    fn flush_text(&mut self) {
        if !self.text_buf.is_empty() || !self.text_citations.is_empty() {
            self.assistant_blocks.push(ContentBlock::Text {
                text: std::mem::take(&mut self.text_buf),
                citations: std::mem::take(&mut self.text_citations),
            });
        }
    }
}

/// Removes any [`ContentBlock::ServerToolUse`] blocks from `blocks` that do not have a matching
/// [`ContentBlock::ServerToolResult`] in the same slice.
fn strip_unfinished_server_tool_uses_in_blocks(blocks: &mut Vec<ContentBlock>) {
    let resolved: HashSet<String> = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ServerToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
            _ => None,
        })
        .collect();
    blocks.retain(|block| match block {
        ContentBlock::ServerToolUse { id, .. } => resolved.contains(id),
        _ => true,
    });
}

/// Strips unfinished [`ContentBlock::ServerToolUse`] blocks from trailing assistant messages
/// in `messages`, dropping any assistant message that becomes empty.
pub(super) fn strip_unfinished_server_tool_uses(messages: &mut Vec<Message>) {
    let trailing_start = messages
        .iter()
        .rposition(|msg| msg.role != Role::Assistant)
        .map_or(0, |idx| idx + 1);
    if trailing_start >= messages.len() {
        return;
    }

    let resolved: HashSet<String> = messages[trailing_start..]
        .iter()
        .flat_map(|msg| msg.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ServerToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
            _ => None,
        })
        .collect();

    for idx in (trailing_start..messages.len()).rev() {
        messages[idx].content.retain(|block| match block {
            ContentBlock::ServerToolUse { id, .. } => resolved.contains(id),
            _ => true,
        });
        if messages[idx].content.is_empty() {
            _ = messages.remove(idx);
        }
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
