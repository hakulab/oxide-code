//! Single-turn wire streaming and response accumulation for [`Agent`](super::Agent).

use futures_util::StreamExt as _;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::client::{Request, ResponseEvent, StopReason, Usage, Wire};
use crate::message::ContentBlock;

use super::AgentEvent;
use super::steering::cancelled_or_pending;

pub(super) struct TurnOutput {
    pub(super) assistant_blocks: Vec<ContentBlock>,
    pub(super) tool_calls: Vec<(String, String, Value)>,
    pub(super) stop_reason: StopReason,
    pub(super) usage: Option<Usage>,
}

struct TurnAccumulator {
    assistant_blocks: Vec<ContentBlock>,
    text_buf: String,
    reasoning_buf: String,
    reasoning_sig: Option<String>,
    tool_calls: Vec<(String, String, Value)>,
    stop_reason: StopReason,
    usage: Option<Usage>,
}

impl TurnAccumulator {
    fn new() -> Self {
        Self {
            assistant_blocks: Vec::new(),
            text_buf: String::new(),
            reasoning_buf: String::new(),
            reasoning_sig: None,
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
                flush_reasoning(
                    &mut self.reasoning_buf,
                    &mut self.reasoning_sig,
                    &mut self.assistant_blocks,
                );
                self.text_buf.push_str(&text);
                tx.send(AgentEvent::TextDelta(text)).is_ok()
            }

            ResponseEvent::ReasoningDelta { text, signature } => {
                flush_text(&mut self.text_buf, &mut self.assistant_blocks);
                self.reasoning_buf.push_str(&text);
                if signature.is_some() {
                    self.reasoning_sig = signature;
                }
                text.is_empty() || tx.send(AgentEvent::ThinkingDelta(text)).is_ok()
            }

            ResponseEvent::RedactedReasoning(data) => {
                flush_reasoning(
                    &mut self.reasoning_buf,
                    &mut self.reasoning_sig,
                    &mut self.assistant_blocks,
                );
                flush_text(&mut self.text_buf, &mut self.assistant_blocks);
                self.assistant_blocks
                    .push(ContentBlock::RedactedReasoning { data });
                true
            }

            ResponseEvent::ToolCall {
                id,
                name,
                arguments,
                thought_signature,
            } => {
                flush_reasoning(
                    &mut self.reasoning_buf,
                    &mut self.reasoning_sig,
                    &mut self.assistant_blocks,
                );
                flush_text(&mut self.text_buf, &mut self.assistant_blocks);
                self.assistant_blocks.push(ContentBlock::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                    thought_signature,
                });
                self.tool_calls.push((id, name, arguments));
                true
            }

            ResponseEvent::Usage(usage) => {
                self.usage = Some(usage);
                tx.send(AgentEvent::TurnUsage(usage)).is_ok()
            }

            ResponseEvent::Done(reason) => {
                self.stop_reason = reason;
                true
            }
        }
    }

    fn finish(mut self, interrupted: bool) -> TurnOutput {
        flush_reasoning(
            &mut self.reasoning_buf,
            &mut self.reasoning_sig,
            &mut self.assistant_blocks,
        );
        flush_text(&mut self.text_buf, &mut self.assistant_blocks);

        if interrupted {
            self.assistant_blocks
                .retain(|block| !matches!(block, ContentBlock::ToolCall { .. }));
            self.tool_calls.clear();
        }

        TurnOutput {
            assistant_blocks: self.assistant_blocks,
            tool_calls: self.tool_calls,
            stop_reason: self.stop_reason,
            usage: self.usage,
        }
    }
}

pub(super) async fn run_turn(
    wire: &dyn Wire,
    req: Request,
    tx: &mpsc::UnboundedSender<AgentEvent>,
    cancel: Option<&CancellationToken>,
) -> Option<TurnOutput> {
    let mut stream = tokio::select! {
        biased;
        () = cancelled_or_pending(cancel) => {
            return Some(TurnAccumulator::new().finish(true));
        }
        res = wire.stream(req) => match res {
            Ok(stream) => stream,

            Err(err) => {
                _ = tx.send(AgentEvent::Error(err.to_string()));
                return None;
            }
        },
    };

    let mut acc = TurnAccumulator::new();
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
                return None;
            }
        };

        if !acc.apply_event(event, tx) {
            return None;
        }
    }

    Some(acc.finish(interrupted))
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
