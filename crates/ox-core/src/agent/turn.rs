//! Single-turn wire streaming and response accumulation for [`Agent`](super::Agent).

use std::time::Instant;

use futures_util::StreamExt as _;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::AgentEvent;
use crate::cancelled_or_pending;
use crate::client::{Request, ResponseEvent, StopReason, Usage, Wire};
use crate::message::ContentBlock;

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
    reasoning_buf: String,
    reasoning_sig: Option<String>,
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
            reasoning_buf: String::new(),
            reasoning_sig: None,
            tool_calls: Vec::new(),
            stop_reason: StopReason::EndTurn,
            usage: None,
        }
    }

    fn record_first_token(&mut self) {
        if self.ttft_ms.is_none() {
            self.ttft_ms = Some(elapsed_ms(self.started));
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

            ResponseEvent::ReasoningDelta { text, signature } => {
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
                text.is_empty() || tx.send(AgentEvent::ThinkingDelta(text)).is_ok()
            }

            ResponseEvent::RedactedReasoning(data) => {
                self.flush_reasoning();
                self.flush_text();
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
                self.flush_reasoning();
                self.flush_text();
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
                true
            }

            ResponseEvent::Done(reason) => {
                self.stop_reason = reason;
                true
            }
        }
    }

    fn finish(mut self, interrupted: bool, duration_ms: u64) -> TurnOutput {
        self.flush_reasoning();
        self.flush_text();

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
            duration_ms,
            ttft_ms: self.ttft_ms,
        }
    }

    fn flush_text(&mut self) {
        if !self.text_buf.is_empty() {
            self.assistant_blocks.push(ContentBlock::Text {
                text: std::mem::take(&mut self.text_buf),
            });
        }
    }

    fn flush_reasoning(&mut self) {
        if !self.reasoning_buf.is_empty() || self.reasoning_sig.is_some() {
            self.assistant_blocks.push(ContentBlock::Reasoning {
                text: std::mem::take(&mut self.reasoning_buf),
                signature: self.reasoning_sig.take(),
            });
        }
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
