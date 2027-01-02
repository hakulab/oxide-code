//! Per-session event sequencer, bounded replay ring buffer, and multi-client fanout bus.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use ox_core::message::Message;
use ox_jsonrpc::Notification as RpcNotification;
use ox_sys::sync::lock_unpoisoned;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::writer::{OutboundWriter, TrySendStatus, WriteStatus};

/// Unique identifier for a connected ACP or daemon client.
pub type ClientId = u64;

/// Default maximum number of serialized `session/update` frames retained in a session's ring
/// buffer.
pub(crate) const DEFAULT_EVENT_RING_MAX_FRAMES: usize = 2_048;

/// Default maximum total serialized byte size retained in a session's ring buffer (4 MiB).
pub(crate) const DEFAULT_EVENT_RING_MAX_BYTES: usize = 4 * 1024 * 1024;

const BUFFERING_CHANNEL_CAPACITY: usize = 512;

/// Replay mode requested when attaching a client to a live session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayMode {
    /// Attach for live updates only without replaying historical or buffered frames.
    None,
    /// Replay persisted session history plus any in-flight turn frames.
    Snapshot,
    /// Replay ring-buffer frames strictly newer than `seq`, falling back to [`Self::Snapshot`]
    /// if `seq` was evicted or exceeds the current `latest_seq`.
    AfterSeq(u64),
}

/// Replay instructions returned atomically when a client subscribes to a [`SessionEventBus`].
pub(crate) struct ReplayPlan {
    /// Latest sequence number published on the session at subscription time (`0` if none).
    pub(crate) latest_seq: u64,
    /// Replay strategy to bring the client up to `latest_seq`.
    pub(crate) strategy: ReplayStrategy,
    /// Live frame receiver buffering events emitted concurrently during replay.
    pub(crate) live_rx: mpsc::Receiver<(u64, Arc<String>)>,
}

/// Strategy selected by [`SessionEventBus::subscribe_and_plan_replay`].
pub(crate) enum ReplayStrategy {
    /// Ring buffer still covers `after_seq`, so send these frames directly in order.
    Delta {
        /// Ring frames with `seq > after_seq`, ordered monotonically.
        frames: Vec<(u64, Arc<String>)>,
    },
    /// Ring buffer was evicted past `after_seq` (or no `after_seq` was given), so caller must
    /// replay `committed_messages` followed by `in_flight_frames`.
    Snapshot {
        /// Committed conversation history snapshot captured atomically at subscription time.
        committed_messages: Arc<Vec<Message>>,
        /// Ring frames from the currently active turn (`seq >= turn_start_seq`), if any.
        in_flight_frames: Vec<(u64, Arc<String>)>,
    },
}

enum SubscriberSink {
    /// Already caught up, publishing directly to the client's outbound writer.
    Live {
        writer: OutboundWriter,
        drop_on_full: bool,
    },
    /// Currently replaying history or delta frames, buffering concurrent live events in a bounded
    /// channel.
    Buffering {
        tx: mpsc::Sender<(u64, Arc<String>)>,
    },
}

struct EventBusState {
    next_seq: u64,
    turn_start_seq: Option<u64>,
    committed_messages: Arc<Vec<Message>>,
    ring: VecDeque<(u64, Arc<String>)>,
    ring_bytes: usize,
    subscribers: HashMap<ClientId, SubscriberSink>,
}

/// Per-session `session/update` sequencer, bounded ring buffer, and multi-subscriber fanout bus.
pub(crate) struct SessionEventBus {
    emit_seq_meta: bool,
    fail_on_no_subscribers: bool,
    max_frames: usize,
    max_bytes: usize,
    state: Mutex<EventBusState>,
}

impl SessionEventBus {
    /// Creates a new event bus with default ring limits ([`DEFAULT_EVENT_RING_MAX_FRAMES`] frames
    /// and [`DEFAULT_EVENT_RING_MAX_BYTES`] bytes).
    ///
    /// When `emit_seq_meta` is `true`, every `session/update` notification includes
    /// `params._meta.seq`. When `fail_on_no_subscribers` is `true` (single-connection stdio mode),
    /// publishing returns [`WriteStatus::Closed`] once all subscribers have disconnected.
    pub fn new(emit_seq_meta: bool, fail_on_no_subscribers: bool) -> Self {
        Self::with_limits(
            emit_seq_meta,
            fail_on_no_subscribers,
            DEFAULT_EVENT_RING_MAX_FRAMES,
            DEFAULT_EVENT_RING_MAX_BYTES,
        )
    }

    /// Creates a new event bus with explicit ring buffer frame and byte limits.
    pub fn with_limits(
        emit_seq_meta: bool,
        fail_on_no_subscribers: bool,
        max_frames: usize,
        max_bytes: usize,
    ) -> Self {
        Self {
            emit_seq_meta,
            fail_on_no_subscribers,
            max_frames: max_frames.max(1),
            max_bytes: max_bytes.max(1),
            state: Mutex::new(EventBusState {
                next_seq: 1,
                turn_start_seq: None,
                committed_messages: Arc::new(Vec::new()),
                ring: VecDeque::new(),
                ring_bytes: 0,
                subscribers: HashMap::new(),
            }),
        }
    }

    /// Returns the most recently assigned sequence number (`0` before any update is published).
    pub fn latest_seq(&self) -> u64 {
        lock_unpoisoned(&self.state).next_seq.saturating_sub(1)
    }

    /// Marks the beginning of an active prompt turn so snapshot-replay attachers receive in-flight
    /// turn frames from this point onward.
    pub fn mark_turn_start(&self) {
        let mut guard = lock_unpoisoned(&self.state);
        guard.turn_start_seq = Some(guard.next_seq);
    }

    /// Replaces the committed conversation history snapshot (used on initial load and `/compact`).
    pub fn set_committed_messages(&self, messages: Vec<Message>) {
        lock_unpoisoned(&self.state).committed_messages = Arc::new(messages);
    }

    /// Atomically publishes the committed turn history and clears the active turn marker so
    /// snapshot attachers never observe an uncommitted or duplicated turn.
    pub fn finish_turn(&self, committed_messages: Vec<Message>) {
        let mut guard = lock_unpoisoned(&self.state);
        guard.committed_messages = Arc::new(committed_messages);
        guard.turn_start_seq = None;
    }

    /// Subscribes `client_id` directly in live delivery mode (no replay needed).
    pub fn subscribe_live(&self, client_id: ClientId, writer: OutboundWriter, drop_on_full: bool) {
        lock_unpoisoned(&self.state).subscribers.insert(
            client_id,
            SubscriberSink::Live {
                writer,
                drop_on_full,
            },
        );
    }

    /// Atomically subscribes `client_id` in buffering mode and computes a `ReplayPlan` before any
    /// snapshot read begins, guaranteeing zero gaps or duplicate frames.
    pub fn subscribe_and_plan_replay(&self, client_id: ClientId, replay: ReplayMode) -> ReplayPlan {
        let (tx, live_rx) = mpsc::channel(BUFFERING_CHANNEL_CAPACITY);
        let mut guard = lock_unpoisoned(&self.state);
        guard
            .subscribers
            .insert(client_id, SubscriberSink::Buffering { tx });

        let latest_seq = guard.next_seq.saturating_sub(1);
        let oldest_seq = guard.ring.front().map(|(seq, _)| *seq);

        let strategy = match replay {
            ReplayMode::None => ReplayStrategy::Delta { frames: Vec::new() },
            ReplayMode::AfterSeq(after) if after == latest_seq => {
                ReplayStrategy::Delta { frames: Vec::new() }
            }
            ReplayMode::AfterSeq(after)
                if after < latest_seq
                    && oldest_seq.is_some_and(|oldest| after.saturating_add(1) >= oldest) =>
            {
                let frames = guard
                    .ring
                    .iter()
                    .filter(|(seq, _)| *seq > after)
                    .map(|(seq, frame)| (*seq, Arc::clone(frame)))
                    .collect();
                ReplayStrategy::Delta { frames }
            }
            ReplayMode::Snapshot | ReplayMode::AfterSeq(_) => {
                let in_flight_frames = match guard.turn_start_seq {
                    Some(start_seq) => guard
                        .ring
                        .iter()
                        .filter(|(seq, _)| *seq >= start_seq)
                        .map(|(seq, frame)| (*seq, Arc::clone(frame)))
                        .collect(),
                    None => Vec::new(),
                };
                ReplayStrategy::Snapshot {
                    committed_messages: Arc::clone(&guard.committed_messages),
                    in_flight_frames,
                }
            }
        };

        ReplayPlan {
            latest_seq,
            strategy,
            live_rx,
        }
    }

    /// Drains any remaining frames buffered in `live_rx` with `seq > last_sent_seq` and atomically
    /// promotes `client_id` from buffering mode to live delivery mode.
    ///
    /// Returns `false` if the client was already unsubscribed or dropped due to lag before
    /// promotion.
    pub async fn finish_replay_and_promote(
        &self,
        client_id: ClientId,
        writer: OutboundWriter,
        mut live_rx: mpsc::Receiver<(u64, Arc<String>)>,
        mut last_sent_seq: u64,
        drop_on_full: bool,
    ) -> bool {
        // First drain frames already queued in `live_rx` asynchronously before acquiring the lock.
        while let Ok((seq, frame)) = live_rx.try_recv() {
            if seq <= last_sent_seq {
                continue;
            }
            last_sent_seq = seq;
            if writer.send_raw_line((*frame).clone()).await == WriteStatus::Closed {
                self.unsubscribe(client_id);
                return false;
            }
        }

        // Acquire the bus lock to drain any final concurrent frames and switch sink atomically.
        let mut guard = lock_unpoisoned(&self.state);
        if !guard.subscribers.contains_key(&client_id) {
            return false;
        }
        while let Ok((seq, frame)) = live_rx.try_recv() {
            if seq <= last_sent_seq {
                continue;
            }
            last_sent_seq = seq;
            match writer.try_send_line((*frame).clone()) {
                TrySendStatus::Sent => {}
                TrySendStatus::Full | TrySendStatus::Closed => {
                    guard.subscribers.remove(&client_id);
                    return false;
                }
            }
        }
        guard.subscribers.insert(
            client_id,
            SubscriberSink::Live {
                writer,
                drop_on_full,
            },
        );
        true
    }

    /// Removes `client_id` from the subscriber set.
    pub fn unsubscribe(&self, client_id: ClientId) {
        lock_unpoisoned(&self.state).subscribers.remove(&client_id);
    }

    /// Returns the number of currently subscribed clients.
    #[cfg(test)]
    pub(crate) fn subscriber_count(&self) -> usize {
        lock_unpoisoned(&self.state).subscribers.len()
    }

    /// Returns `true` when this bus should treat zero live subscribers as a closed output stream.
    pub fn is_closed(&self) -> bool {
        if !self.fail_on_no_subscribers {
            return false;
        }
        let guard = lock_unpoisoned(&self.state);
        guard.subscribers.values().all(|sink| match sink {
            SubscriberSink::Live { writer, .. } => writer.is_closed(),
            SubscriberSink::Buffering { tx } => tx.is_closed(),
        })
    }

    /// Assigns the next monotonic `seq`, buffers the serialized `session/update` frame in the ring
    /// buffer, and fans it out to all subscribed clients.
    ///
    /// Slow multi-client subscribers whose channel is full are dropped via `try_send` so they
    /// never block the session worker or other clients.
    pub async fn publish_update(&self, session_id: &str, update: Value) -> WriteStatus {
        self.publish_update_with_meta(session_id, update, None)
            .await
    }

    /// Assigns the next monotonic `seq`, attaches optional `extra_meta` fields to `params._meta`,
    /// buffers the serialized `session/update` frame in the ring buffer, and fans it out to all
    /// subscribed clients.
    pub async fn publish_update_with_meta(
        &self,
        session_id: &str,
        update: Value,
        extra_meta: Option<serde_json::Map<String, Value>>,
    ) -> WriteStatus {
        let Some(fanout) = self.record_and_fanout(session_id, &update, extra_meta) else {
            return WriteStatus::Closed;
        };

        let mut closed_blocking = Vec::new();
        for (client_id, writer) in fanout.blocking_writers {
            if writer.send_raw_line((*fanout.frame).clone()).await == WriteStatus::Closed {
                closed_blocking.push(client_id);
            }
        }
        if !closed_blocking.is_empty() {
            let mut guard = lock_unpoisoned(&self.state);
            for client_id in closed_blocking {
                guard.subscribers.remove(&client_id);
            }
            if self.fail_on_no_subscribers && guard.subscribers.is_empty() {
                return WriteStatus::Closed;
            }
        } else if self.fail_on_no_subscribers && !fanout.any_remaining {
            return WriteStatus::Closed;
        }

        WriteStatus::Written
    }

    fn record_and_fanout(
        &self,
        session_id: &str,
        update: &Value,
        extra_meta: Option<serde_json::Map<String, Value>>,
    ) -> Option<PublishFanout> {
        let mut guard = lock_unpoisoned(&self.state);
        let seq = guard.next_seq;
        guard.next_seq = seq.saturating_add(1);

        let mut meta = extra_meta.unwrap_or_default();
        if self.emit_seq_meta {
            meta.insert("seq".to_owned(), json!(seq));
        }
        let params = if meta.is_empty() {
            json!({
                "sessionId": session_id,
                "update": update,
            })
        } else {
            json!({
                "sessionId": session_id,
                "update": update,
                "_meta": Value::Object(meta),
            })
        };
        let notification = RpcNotification::new("session/update", params);
        let Ok(serialized) = serde_json::to_string(&notification) else {
            tracing::warn!(
                session_id = %session_id,
                "failed to serialize ACP session/update"
            );
            return None;
        };
        let frame = Arc::new(serialized);

        guard.ring_bytes = guard.ring_bytes.saturating_add(frame.len());
        guard.ring.push_back((seq, Arc::clone(&frame)));
        while guard.ring.len() > self.max_frames
            || (guard.ring.len() > 1 && guard.ring_bytes > self.max_bytes)
        {
            if let Some((_, evicted)) = guard.ring.pop_front() {
                guard.ring_bytes = guard.ring_bytes.saturating_sub(evicted.len());
            } else {
                break;
            }
        }

        let mut lagged_or_closed = Vec::new();
        let mut blocking_writers = Vec::new();
        for (&client_id, sink) in &guard.subscribers {
            match sink {
                SubscriberSink::Live {
                    writer,
                    drop_on_full: true,
                } => match writer.try_send_line((*frame).clone()) {
                    TrySendStatus::Sent => {}
                    TrySendStatus::Full => {
                        tracing::debug!(
                            session_id = %session_id,
                            client_id,
                            seq,
                            "dropping lagged session subscriber"
                        );
                        lagged_or_closed.push(client_id);
                    }
                    TrySendStatus::Closed => lagged_or_closed.push(client_id),
                },
                SubscriberSink::Live {
                    writer,
                    drop_on_full: false,
                } => blocking_writers.push((client_id, writer.clone())),
                SubscriberSink::Buffering { tx } => match tx.try_send((seq, Arc::clone(&frame))) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        tracing::debug!(
                            session_id = %session_id,
                            client_id,
                            seq,
                            "dropping lagged buffering subscriber"
                        );
                        lagged_or_closed.push(client_id);
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => lagged_or_closed.push(client_id),
                },
            }
        }
        for client_id in lagged_or_closed {
            guard.subscribers.remove(&client_id);
        }
        let any_remaining = !guard.subscribers.is_empty();
        Some(PublishFanout {
            frame,
            blocking_writers,
            any_remaining,
        })
    }
}

struct PublishFanout {
    frame: Arc<String>,
    blocking_writers: Vec<(ClientId, OutboundWriter)>,
    any_remaining: bool,
}

#[cfg(test)]
mod tests {
    use ox_core::message::Message;
    use serde_json::{Value, json};

    use super::{ReplayMode, ReplayStrategy, SessionEventBus};
    use crate::writer::{OutboundWriter, WriteStatus};

    #[tokio::test]
    async fn monotonic_seq_and_delta_vs_snapshot_replay() {
        let bus = SessionEventBus::with_limits(true, false, 3, 1024 * 1024);

        for idx in 1..=5u64 {
            let status = bus
                .publish_update(
                    "session-1",
                    json!({ "sessionUpdate": "agent_message_chunk", "n": idx }),
                )
                .await;
            assert_eq!(status, WriteStatus::Written);
        }
        assert_eq!(bus.latest_seq(), 5);

        // Ring retains seq 3, 4, 5. `after_seq = 2` (oldest - 1) hits delta replay.
        let delta_plan = bus.subscribe_and_plan_replay(1, ReplayMode::AfterSeq(2));
        assert_eq!(delta_plan.latest_seq, 5);
        match delta_plan.strategy {
            ReplayStrategy::Delta { frames } => {
                let sequences: Vec<u64> = frames.iter().map(|(seq, _)| *seq).collect();
                assert_eq!(sequences, vec![3, 4, 5]);
                let parsed: Value = serde_json::from_str(&frames[0].1).expect("json");
                assert_eq!(parsed["params"]["_meta"]["seq"], 3);
            }
            ReplayStrategy::Snapshot { .. } => panic!("expected delta replay for after_seq=2"),
        }

        // `after_seq = 5` (caught up) yields empty delta.
        let caught_up = bus.subscribe_and_plan_replay(2, ReplayMode::AfterSeq(5));
        match caught_up.strategy {
            ReplayStrategy::Delta { frames } => assert_eq!(frames.len(), 0),
            ReplayStrategy::Snapshot { .. } => panic!("expected empty delta for after_seq=5"),
        }

        // `after_seq > latest_seq` (for example, after a daemon restart) falls back to snapshot.
        let ahead_plan = bus.subscribe_and_plan_replay(4, ReplayMode::AfterSeq(99));
        assert!(matches!(
            ahead_plan.strategy,
            ReplayStrategy::Snapshot { .. }
        ));

        // `after_seq = 1` was evicted so it falls back to snapshot.
        bus.mark_turn_start();
        _ = bus
            .publish_update("session-1", json!({ "sessionUpdate": "in_flight" }))
            .await;
        let snapshot_plan = bus.subscribe_and_plan_replay(3, ReplayMode::AfterSeq(1));
        assert_eq!(snapshot_plan.latest_seq, 6);
        match snapshot_plan.strategy {
            ReplayStrategy::Snapshot {
                in_flight_frames, ..
            } => {
                assert_eq!(in_flight_frames.len(), 1);
                assert_eq!(in_flight_frames[0].0, 6);
            }
            ReplayStrategy::Delta { .. } => panic!("expected snapshot fallback for evicted seq"),
        }
    }

    #[tokio::test]
    async fn slow_client_is_dropped_without_blocking_fast_client() {
        let bus = SessionEventBus::new(true, false);

        // Slow client with tiny channel capacity = 1, never drained.
        let (slow_writer, _slow_rx, _slow_closed) = OutboundWriter::channel_with_capacity(1);
        let (fast_writer, mut fast_rx, _fast_closed) = OutboundWriter::channel_with_capacity(16);

        bus.subscribe_live(1, slow_writer, true);
        bus.subscribe_live(2, fast_writer, true);
        assert_eq!(bus.subscriber_count(), 2);

        for i in 0..4 {
            assert_eq!(
                bus.publish_update("session-1", json!({ "i": i })).await,
                WriteStatus::Written
            );
        }

        // Slow client was evicted while fast client received all 4 frames.
        assert_eq!(bus.subscriber_count(), 1);
        for i in 0..4 {
            let line = fast_rx.recv().await.expect("fast client frame");
            let val: Value = serde_json::from_str(&line).expect("json");
            assert_eq!(val["params"]["update"]["i"], i);
            assert_eq!(val["params"]["_meta"]["seq"], i + 1);
        }
    }

    #[tokio::test]
    async fn subscribe_before_snapshot_deduplicates_concurrent_live_events() {
        let bus = SessionEventBus::new(true, false);
        _ = bus.publish_update("session-1", json!({ "n": 1 })).await;
        _ = bus.publish_update("session-1", json!({ "n": 2 })).await;

        let plan = bus.subscribe_and_plan_replay(10, ReplayMode::AfterSeq(0));
        assert_eq!(plan.latest_seq, 2);

        // Publish seq 3 concurrently while client is replaying 1..=2.
        _ = bus.publish_update("session-1", json!({ "n": 3 })).await;

        let (writer, mut out_rx, _closed) = OutboundWriter::channel();
        let ReplayStrategy::Delta { frames } = plan.strategy else {
            panic!("expected delta");
        };
        for (_, frame) in &frames {
            assert_eq!(
                writer.send_raw_line((**frame).clone()).await,
                WriteStatus::Written
            );
        }
        assert!(
            bus.finish_replay_and_promote(10, writer, plan.live_rx, plan.latest_seq, true)
                .await
        );

        // Publish seq 4 after promotion.
        _ = bus.publish_update("session-1", json!({ "n": 4 })).await;

        let mut received_sequences = Vec::new();
        for _ in 0..4 {
            let line = out_rx.recv().await.expect("frame");
            let val: Value = serde_json::from_str(&line).expect("json");
            received_sequences.push(val["params"]["_meta"]["seq"].as_u64().expect("seq"));
        }
        assert_eq!(received_sequences, vec![1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn snapshot_replay_tracks_committed_messages_atomically_across_turn_and_compaction() {
        let bus = SessionEventBus::new(true, false);
        let turn1 = vec![Message::user("turn 1"), Message::assistant("reply 1")];
        bus.set_committed_messages(turn1.clone());

        bus.mark_turn_start();
        _ = bus
            .publish_update("session-1", json!({ "sessionUpdate": "in_flight_turn_2" }))
            .await;

        let mid_turn = bus.subscribe_and_plan_replay(1, ReplayMode::Snapshot);
        match mid_turn.strategy {
            ReplayStrategy::Snapshot {
                committed_messages,
                in_flight_frames,
            } => {
                assert_eq!(*committed_messages, turn1);
                let sequences: Vec<u64> = in_flight_frames.iter().map(|(seq, _)| *seq).collect();
                assert_eq!(sequences, vec![1]);
                assert!(in_flight_frames[0].1.contains("in_flight_turn_2"));
            }
            ReplayStrategy::Delta { .. } => panic!("expected snapshot strategy"),
        }

        let after_turn2 = vec![
            Message::user("turn 1"),
            Message::assistant("reply 1"),
            Message::user("turn 2"),
            Message::assistant("reply 2"),
        ];
        bus.finish_turn(after_turn2.clone());
        let post_turn = bus.subscribe_and_plan_replay(2, ReplayMode::Snapshot);
        match post_turn.strategy {
            ReplayStrategy::Snapshot {
                committed_messages,
                in_flight_frames,
            } => {
                assert_eq!(*committed_messages, after_turn2);
                assert_eq!(in_flight_frames, Vec::new());
            }
            ReplayStrategy::Delta { .. } => panic!("expected snapshot strategy"),
        }

        let compacted = vec![Message::user("compacted summary")];
        bus.set_committed_messages(compacted.clone());
        let post_compact = bus.subscribe_and_plan_replay(3, ReplayMode::Snapshot);
        match post_compact.strategy {
            ReplayStrategy::Snapshot {
                committed_messages,
                in_flight_frames,
            } => {
                assert_eq!(*committed_messages, compacted);
                assert_eq!(in_flight_frames, Vec::new());
            }
            ReplayStrategy::Delta { .. } => panic!("expected snapshot strategy"),
        }
    }

    #[tokio::test]
    async fn ring_evicts_by_byte_budget_and_retains_single_oversized_frame() {
        // Measure one serialized frame to choose a tight byte budget that holds at most 2 frames.
        let probe = SessionEventBus::with_limits(true, false, 16, 1024);
        let payload = "x".repeat(60);
        probe
            .publish_update(
                "s1",
                json!({ "sessionUpdate": "agent_message_chunk", "text": format!("{payload}-0") }),
            )
            .await;
        let single_frame_bytes = super::lock_unpoisoned(&probe.state).ring_bytes;

        let bus = SessionEventBus::with_limits(true, false, 16, single_frame_bytes * 2);
        for i in 1..=3 {
            bus.publish_update(
                "s1",
                json!({ "sessionUpdate": "agent_message_chunk", "text": format!("{payload}-{i}") }),
            )
            .await;
        }
        // Frame 1 must have been evicted by byte budget while frames 2 and 3 remain.
        let plan_evicted = bus.subscribe_and_plan_replay(1, ReplayMode::AfterSeq(0));
        assert!(
            matches!(plan_evicted.strategy, ReplayStrategy::Snapshot { .. }),
            "after_seq=0 must fall back to snapshot once seq 1 is evicted by byte budget"
        );
        let plan_kept = bus.subscribe_and_plan_replay(2, ReplayMode::AfterSeq(1));
        match plan_kept.strategy {
            ReplayStrategy::Delta { frames } => {
                let sequences: Vec<u64> = frames.iter().map(|(seq, _)| *seq).collect();
                assert_eq!(sequences, vec![2, 3]);
            }
            ReplayStrategy::Snapshot { .. } => panic!("expected delta for sequences 2..=3"),
        }

        // A single frame larger than max_bytes must still be retained (ring never becomes empty).
        let huge = "y".repeat(single_frame_bytes * 4);
        bus.publish_update(
            "s1",
            json!({ "sessionUpdate": "agent_message_chunk", "text": huge }),
        )
        .await;
        let plan_oversized = bus.subscribe_and_plan_replay(3, ReplayMode::AfterSeq(3));
        match plan_oversized.strategy {
            ReplayStrategy::Delta { frames } => {
                assert_eq!(frames.len(), 1);
                assert_eq!(frames[0].0, 4);
                assert!(frames[0].1.contains(&huge));
            }
            ReplayStrategy::Snapshot { .. } => {
                panic!("single oversized frame must remain retained in ring buffer")
            }
        }
    }
}
