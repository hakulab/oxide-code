//! Live progress tracking and trailing-edge coalescing for foreground subagent runs.

use std::time::Duration;

use futures_util::StreamExt as _;

use crate::agent::{AgentEvent, AgentEventStream};
use crate::tools::ToolProgressSink;

pub(super) const DEFAULT_PROGRESS_THROTTLE: Duration = Duration::from_millis(150);
pub(super) const MAX_PROGRESS_DETAIL_CHARS: usize = 36;

pub(super) async fn next_event_with_progress(
    stream: &mut AgentEventStream,
    progress: Option<&mut SubagentProgressTracker>,
) -> Option<AgentEvent> {
    let Some(progress) = progress else {
        return stream.next().await;
    };
    loop {
        if let Some(deadline) = progress.next_flush_deadline() {
            tokio::select! {
                biased;
                event = stream.next() => return event,
                () = tokio::time::sleep_until(deadline) => progress.flush_pending(),
            }
        } else {
            return stream.next().await;
        }
    }
}

struct PendingProgress {
    detail: String,
    deadline: tokio::time::Instant,
    advances_turn: bool,
}

pub(super) struct SubagentProgressTracker {
    sink: ToolProgressSink,
    throttle: Duration,
    turn: usize,
    in_flight_tools: usize,
    awaiting_next_turn: bool,
    last_emitted: Option<String>,
    last_emitted_at: Option<tokio::time::Instant>,
    pending: Option<PendingProgress>,
}

impl SubagentProgressTracker {
    pub(super) fn started(sink: ToolProgressSink) -> Self {
        let mut tracker = Self::new(sink);
        tracker.emit_initial();
        tracker
    }

    pub(super) fn new(sink: ToolProgressSink) -> Self {
        Self::with_throttle(sink, DEFAULT_PROGRESS_THROTTLE)
    }

    pub(super) fn with_throttle(sink: ToolProgressSink, throttle: Duration) -> Self {
        Self {
            sink,
            throttle,
            turn: 1,
            in_flight_tools: 0,
            awaiting_next_turn: false,
            last_emitted: None,
            last_emitted_at: None,
            pending: None,
        }
    }

    pub(super) fn emit_initial(&mut self) {
        self.record(format_progress_detail(self.turn, "thinking"));
    }

    pub(super) fn observe(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::ThinkingDelta(text) if !text.is_empty() => {
                self.advance_turn_if_awaiting();
                self.record(format_progress_detail(self.turn, "thinking"));
            }

            AgentEvent::TextDelta(text) if !text.is_empty() => {
                self.advance_turn_if_awaiting();
                self.record(format_progress_detail(self.turn, "responding"));
            }

            AgentEvent::TurnUsage(_) => {
                if self.awaiting_next_turn {
                    self.turn += 1;
                } else {
                    self.awaiting_next_turn = true;
                }
            }

            AgentEvent::ToolCallStart { name, .. } => {
                // Keep `awaiting_next_turn` unchanged so multi-tool batches stay on the same turn.
                self.in_flight_tools += 1;
                let tool_name = ox_protocol::display::sanitize_single_line(name)
                    .unwrap_or_else(|| "tool".to_owned());
                self.record(format_progress_detail(self.turn, &tool_name));
            }

            AgentEvent::ToolResult { .. } => {
                self.in_flight_tools = self.in_flight_tools.saturating_sub(1);
                if self.in_flight_tools == 0 {
                    self.awaiting_next_turn = true;
                    self.schedule_trailing(format_progress_detail(self.turn + 1, "thinking"));
                }
            }

            AgentEvent::Compacting { .. } => {
                self.advance_turn_if_awaiting();
                self.record(format_progress_detail(self.turn, "compacting"));
            }

            AgentEvent::Done { .. } | AgentEvent::Error(_) | AgentEvent::PromptRejected { .. } => {
                self.cancel_pending();
            }

            AgentEvent::ThinkingDelta(_)
            | AgentEvent::TextDelta(_)
            | AgentEvent::ToolProgress { .. }
            | AgentEvent::ServerToolUse { .. }
            | AgentEvent::ServerToolResult { .. }
            | AgentEvent::Citation(_)
            | AgentEvent::SteeringInjected { .. }
            | AgentEvent::SteeringRejected { .. }
            | AgentEvent::Compacted { .. }
            | AgentEvent::CompactionFailed { .. }
            | AgentEvent::CompactionWarning(_)
            | AgentEvent::SessionModeChanged(_) => {}
        }
    }

    pub(super) fn next_flush_deadline(&self) -> Option<tokio::time::Instant> {
        self.pending.as_ref().map(|pending| pending.deadline)
    }

    pub(super) fn flush_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            if pending.advances_turn {
                self.advance_turn_if_awaiting();
            }
            self.emit(pending.detail, tokio::time::Instant::now());
        }
    }

    fn cancel_pending(&mut self) {
        self.pending = None;
    }

    const fn advance_turn_if_awaiting(&mut self) {
        if self.awaiting_next_turn {
            self.turn += 1;
            self.awaiting_next_turn = false;
        }
    }

    fn record(&mut self, detail: String) {
        if self.last_emitted.as_deref() == Some(detail.as_str()) {
            self.pending = None;
            return;
        }
        let now = tokio::time::Instant::now();
        match self.last_emitted_at {
            Some(at) if now.saturating_duration_since(at) < self.throttle => {
                self.pending = Some(PendingProgress {
                    detail,
                    deadline: at + self.throttle,
                    advances_turn: false,
                });
            }
            _ => {
                self.emit(detail, now);
                self.pending = None;
            }
        }
    }

    fn schedule_trailing(&mut self, detail: String) {
        if self.last_emitted.as_deref() == Some(detail.as_str()) {
            self.pending = None;
            return;
        }
        let deadline = tokio::time::Instant::now() + self.throttle;
        self.pending = Some(PendingProgress {
            detail,
            deadline,
            advances_turn: true,
        });
    }

    fn emit(&mut self, detail: String, now: tokio::time::Instant) {
        self.sink.report(&detail);
        self.last_emitted = Some(detail);
        self.last_emitted_at = Some(now);
    }
}

fn format_progress_detail(turn: usize, activity: &str) -> String {
    let raw = format!("turn {turn} · {activity}");
    ox_protocol::display::sanitize_single_line_checked(&raw, MAX_PROGRESS_DETAIL_CHARS)
        .0
        .unwrap_or_default()
}
