//! Single-task timer engine with misfire handling, prompt enqueueing, and standing-state reporting.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use ox_jsonrpc::{PeerHandle, RpcError};
use ox_protocol::plugin::{
    HOST_METHOD_ENQUEUE_PROMPT, HOST_METHOD_STANDING_STATE, HostEnqueuePromptParams,
    HostEnqueuePromptResult, HostStandingStateParams,
};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::cron::CronExpr;
use crate::store::{Schedule, ScheduleFile, Trigger, load_store, next_schedule_id, save_store};

/// Maximum delay past `fire_at_ms` within which a one-shot timer still fires (5 minutes).
pub const ONE_SHOT_GRACE_WINDOW_MS: i64 = 5 * 60 * 1_000;

/// Maximum delay past `next_fire_at_ms` within which a recurring job fires instead of skipping
/// missed occurrences (60 seconds).
pub const RECURRING_MISFIRE_GRACE_MS: i64 = 60 * 1_000;

/// Wall-clock source for schedule timing in Unix epoch milliseconds.
pub trait Clock: Send + Sync + 'static {
    /// Returns the current Unix epoch timestamp in milliseconds.
    fn now_ms(&self) -> i64;
}

/// Production wall-clock backed by [`jiff::Timestamp::now`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        Timestamp::now().as_millisecond()
    }
}

/// Outbound host callback sink used by [`ScheduleEngine`].
pub trait HostSink: Send + Sync + 'static {
    /// Enqueues a due schedule prompt into the target host session.
    fn enqueue_prompt(
        &self,
        params: HostEnqueuePromptParams,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<HostEnqueuePromptResult, RpcError>> + Send + '_>>;

    /// Reports the current number of active standing schedules to the host.
    fn standing_state(&self, active_count: usize) -> Result<()>;
}

impl HostSink for PeerHandle {
    fn enqueue_prompt(
        &self,
        params: HostEnqueuePromptParams,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<HostEnqueuePromptResult, RpcError>> + Send + '_>> {
        Box::pin(async move {
            self.call(HOST_METHOD_ENQUEUE_PROMPT, &params, Some(&cancel))
                .await
        })
    }

    fn standing_state(&self, active_count: usize) -> Result<()> {
        let payload = serde_json::to_value(HostStandingStateParams { active_count })
            .context("failed to serialize host/standing_state params")?;
        self.send_notification(HOST_METHOD_STANDING_STATE, Some(payload))
            .context("failed to send host/standing_state notification")
    }
}

struct EngineState {
    store_path: PathBuf,
    file: ScheduleFile,
    last_reported_active_count: usize,
}

/// Shared scheduler engine owning persisted state and the timer wake signal.
pub struct ScheduleEngine {
    state: Mutex<EngineState>,
    notify: Notify,
    clock: Arc<dyn Clock>,
    sink: Arc<dyn HostSink>,
}

impl ScheduleEngine {
    /// Loads persisted schedules from `store_path` and emits an initial `host/standing_state`
    /// notification when at least one schedule is enabled.
    pub fn load(
        store_path: PathBuf,
        clock: Arc<dyn Clock>,
        sink: Arc<dyn HostSink>,
    ) -> Result<Arc<Self>> {
        let mut file = load_store(&store_path)?;
        let now = clock.now_ms();
        let mut mutated = false;

        for schedule in &mut file.schedules {
            if schedule.enabled && schedule.next_fire_at_ms.is_none() {
                if let Ok(next) = compute_next_fire(&schedule.trigger, now) {
                    schedule.next_fire_at_ms = Some(next);
                } else {
                    schedule.enabled = false;
                }
                mutated = true;
            }
        }

        if mutated {
            save_store(&store_path, &file)?;
        }

        let active = active_count(&file.schedules);
        if active > 0 {
            _ = sink.standing_state(active);
        }

        Ok(Arc::new(Self {
            state: Mutex::new(EngineState {
                store_path,
                file,
                last_reported_active_count: active,
            }),
            notify: Notify::new(),
            clock,
            sink,
        }))
    }

    /// Returns the current clock timestamp in Unix epoch milliseconds.
    pub fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    /// Lists schedules, optionally filtering out disabled schedules.
    pub fn list(&self, include_disabled: bool) -> Vec<Schedule> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .file
            .schedules
            .iter()
            .filter(|schedule| include_disabled || schedule.enabled)
            .cloned()
            .collect()
    }

    /// Creates, persists, and arms a new schedule.
    pub fn add(
        &self,
        trigger: Trigger,
        prompt: &str,
        session_id: Option<String>,
        cwd: Option<PathBuf>,
    ) -> Result<Schedule> {
        let prompt = prompt.trim().to_owned();
        if prompt.is_empty() {
            bail!("schedule prompt must not be empty");
        }

        let now = self.clock.now_ms();
        let next_fire = compute_next_fire(&trigger, now)?;

        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let id = next_schedule_id(&state.file.schedules);
        let schedule = Schedule {
            id,
            session_id,
            cwd,
            prompt,
            trigger,
            enabled: true,
            next_fire_at_ms: Some(next_fire),
            last_fired_at_ms: None,
            fire_count: 0,
            created_at_ms: now,
        };

        state.file.schedules.push(schedule.clone());
        if let Err(err) = save_store(&state.store_path, &state.file) {
            _ = state.file.schedules.pop();
            return Err(err);
        }
        self.sync_standing_state(&mut state);
        drop(state);

        self.notify.notify_one();
        Ok(schedule)
    }

    /// Pauses an existing schedule by ID.
    pub fn pause(&self, id: &str) -> Result<Schedule> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(idx) = state.file.schedules.iter().position(|s| s.id == id) else {
            bail!("schedule `{id}` not found");
        };

        let prev = state.file.schedules[idx].clone();
        state.file.schedules[idx].enabled = false;
        state.file.schedules[idx].next_fire_at_ms = None;

        if let Err(err) = save_store(&state.store_path, &state.file) {
            state.file.schedules[idx] = prev;
            return Err(err);
        }

        let updated = state.file.schedules[idx].clone();
        self.sync_standing_state(&mut state);
        drop(state);

        self.notify.notify_one();
        Ok(updated)
    }

    /// Resumes a paused schedule by ID, recomputing its next fire timestamp.
    pub fn resume(&self, id: &str) -> Result<Schedule> {
        let now = self.clock.now_ms();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(idx) = state.file.schedules.iter().position(|s| s.id == id) else {
            bail!("schedule `{id}` not found");
        };

        let next_fire = compute_next_fire(&state.file.schedules[idx].trigger, now)?;
        let prev = state.file.schedules[idx].clone();
        state.file.schedules[idx].enabled = true;
        state.file.schedules[idx].next_fire_at_ms = Some(next_fire);

        if let Err(err) = save_store(&state.store_path, &state.file) {
            state.file.schedules[idx] = prev;
            return Err(err);
        }

        let updated = state.file.schedules[idx].clone();
        self.sync_standing_state(&mut state);
        drop(state);

        self.notify.notify_one();
        Ok(updated)
    }

    /// Cancels and removes a schedule by ID.
    pub fn cancel(&self, id: &str) -> Result<Schedule> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(idx) = state.file.schedules.iter().position(|s| s.id == id) else {
            bail!("schedule `{id}` not found");
        };

        let removed = state.file.schedules.remove(idx);
        if let Err(err) = save_store(&state.store_path, &state.file) {
            state.file.schedules.insert(idx, removed);
            return Err(err);
        }

        self.sync_standing_state(&mut state);
        drop(state);

        self.notify.notify_one();
        Ok(removed)
    }

    /// Spawns the single background timer loop that sleeps until the earliest due schedule,
    /// waking immediately on store mutations or `cancel`.
    pub fn spawn_loop(self: &Arc<Self>, cancel: CancellationToken) -> JoinHandle<()> {
        let engine = Arc::clone(self);
        tokio::spawn(async move {
            engine.run_loop(cancel).await;
        })
    }

    async fn run_loop(&self, cancel: CancellationToken) {
        loop {
            if cancel.is_cancelled() {
                break;
            }

            let earliest_due = {
                let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                state
                    .file
                    .schedules
                    .iter()
                    .filter(|schedule| schedule.enabled)
                    .filter_map(|schedule| schedule.next_fire_at_ms)
                    .min()
            };

            let Some(due_ms) = earliest_due else {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    () = self.notify.notified() => continue,
                }
            };

            let now = self.clock.now_ms();
            if due_ms > now {
                let wait_ms = u64::try_from(due_ms - now).unwrap_or(0);
                let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    () = self.notify.notified() => continue,
                    () = tokio::time::sleep_until(deadline) => continue,
                }
            }

            let due_prompts = self.collect_and_advance_due(now);
            for params in due_prompts {
                if cancel.is_cancelled() {
                    return;
                }
                _ = self.sink.enqueue_prompt(params, cancel.clone()).await;
            }
        }
    }

    fn collect_and_advance_due(&self, now: i64) -> Vec<HostEnqueuePromptParams> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut to_fire = Vec::new();
        let mut mutated = false;

        for schedule in &mut state.file.schedules {
            let Some(due_ms) = schedule.next_fire_at_ms else {
                continue;
            };
            if !schedule.enabled || due_ms > now {
                continue;
            }

            mutated = true;
            let lag_ms = now.saturating_sub(due_ms);

            match &schedule.trigger {
                Trigger::OneShot { .. } => {
                    schedule.enabled = false;
                    schedule.next_fire_at_ms = None;
                    if lag_ms <= ONE_SHOT_GRACE_WINDOW_MS {
                        schedule.last_fired_at_ms = Some(now);
                        schedule.fire_count = schedule.fire_count.saturating_add(1);
                        to_fire.push(build_enqueue_params(schedule));
                    }
                }

                Trigger::Interval { every_secs } => {
                    let every_ms = i64::try_from(*every_secs)
                        .unwrap_or(i64::MAX / 1_000)
                        .saturating_mul(1_000)
                        .max(1_000);
                    let grace_ms = every_ms.min(RECURRING_MISFIRE_GRACE_MS);
                    let steps = lag_ms / every_ms + 1;
                    schedule.next_fire_at_ms =
                        Some(due_ms.saturating_add(steps.saturating_mul(every_ms)));

                    if lag_ms <= grace_ms {
                        schedule.last_fired_at_ms = Some(now);
                        schedule.fire_count = schedule.fire_count.saturating_add(1);
                        to_fire.push(build_enqueue_params(schedule));
                    }
                }

                Trigger::Cron { expr, tz } => {
                    let next = CronExpr::parse(expr)
                        .ok()
                        .zip(TimeZone::get(tz).ok())
                        .and_then(|(parsed, zone)| parsed.next_fire_after(now, &zone));
                    if let Some(next_ms) = next {
                        schedule.next_fire_at_ms = Some(next_ms);
                    } else {
                        schedule.enabled = false;
                        schedule.next_fire_at_ms = None;
                    }

                    if lag_ms <= RECURRING_MISFIRE_GRACE_MS {
                        schedule.last_fired_at_ms = Some(now);
                        schedule.fire_count = schedule.fire_count.saturating_add(1);
                        to_fire.push(build_enqueue_params(schedule));
                    }
                }
            }
        }

        if mutated {
            _ = save_store(&state.store_path, &state.file);
            self.sync_standing_state(&mut state);
        }

        to_fire
    }

    fn sync_standing_state(&self, state: &mut EngineState) {
        let active = active_count(&state.file.schedules);
        if active != state.last_reported_active_count {
            state.last_reported_active_count = active;
            _ = self.sink.standing_state(active);
        }
    }
}

fn active_count(schedules: &[Schedule]) -> usize {
    schedules.iter().filter(|schedule| schedule.enabled).count()
}

fn build_enqueue_params(schedule: &Schedule) -> HostEnqueuePromptParams {
    HostEnqueuePromptParams {
        prompt: schedule.prompt.clone(),
        session_id: schedule.session_id.clone(),
        source: Some(format!("schedule:{}", schedule.id)),
        wake_if_idle: true,
    }
}

/// Validates `trigger` and computes its next firing timestamp strictly after `now_ms`.
pub fn compute_next_fire(trigger: &Trigger, now_ms: i64) -> Result<i64> {
    match trigger {
        Trigger::OneShot { fire_at_ms } => {
            if *fire_at_ms <= now_ms {
                bail!("one-shot fire timestamp must be in the future");
            }
            Ok(*fire_at_ms)
        }

        Trigger::Interval { every_secs } => {
            if *every_secs == 0 {
                bail!("interval must be at least 1 second");
            }
            let delta_ms = i64::try_from(*every_secs)
                .ok()
                .and_then(|secs| secs.checked_mul(1_000))
                .context("interval duration overflow")?;
            now_ms
                .checked_add(delta_ms)
                .context("interval next-fire timestamp overflow")
        }

        Trigger::Cron { expr, tz } => {
            let parsed = CronExpr::parse(expr)?;
            let zone =
                TimeZone::get(tz).with_context(|| format!("unknown IANA timezone `{tz}`"))?;
            parsed.next_fire_after(now_ms, &zone).with_context(|| {
                format!("cron expression `{expr}` has no future firing date within 8 years")
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use anyhow::Result;
    use jiff::Timestamp;
    use ox_jsonrpc::RpcError;
    use ox_protocol::plugin::{EnqueueDelivery, HostEnqueuePromptParams, HostEnqueuePromptResult};
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    use super::{Clock, HostSink, ScheduleEngine};
    use crate::store::{Trigger, load_store};

    struct TestClock {
        base_ms: i64,
        start: tokio::time::Instant,
        offset_ms: AtomicI64,
    }

    impl TestClock {
        fn new(iso: &str) -> Arc<Self> {
            let base_ms = iso
                .parse::<Timestamp>()
                .expect("valid timestamp")
                .as_millisecond();
            Arc::new(Self {
                base_ms,
                start: tokio::time::Instant::now(),
                offset_ms: AtomicI64::new(0),
            })
        }

        fn jump_wall_clock(&self, delta_ms: i64) {
            self.offset_ms.fetch_add(delta_ms, Ordering::SeqCst);
        }
    }

    impl Clock for TestClock {
        fn now_ms(&self) -> i64 {
            let elapsed = i64::try_from(self.start.elapsed().as_millis()).unwrap_or(i64::MAX);
            self.base_ms
                .saturating_add(elapsed)
                .saturating_add(self.offset_ms.load(Ordering::SeqCst))
        }
    }

    #[derive(Default)]
    struct MockSink {
        enqueued: Mutex<Vec<HostEnqueuePromptParams>>,
        standing_states: Mutex<Vec<usize>>,
    }

    impl MockSink {
        fn enqueued(&self) -> Vec<HostEnqueuePromptParams> {
            self.enqueued.lock().expect("lock enqueued").clone()
        }

        fn standing_states(&self) -> Vec<usize> {
            self.standing_states
                .lock()
                .expect("lock standing_states")
                .clone()
        }
    }

    impl HostSink for MockSink {
        fn enqueue_prompt(
            &self,
            params: HostEnqueuePromptParams,
            _cancel: CancellationToken,
        ) -> Pin<Box<dyn Future<Output = Result<HostEnqueuePromptResult, RpcError>> + Send + '_>>
        {
            self.enqueued.lock().expect("lock enqueued").push(params);
            Box::pin(async {
                Ok(HostEnqueuePromptResult {
                    accepted: true,
                    delivery: EnqueueDelivery::StartedTurn,
                })
            })
        }

        fn standing_state(&self, active_count: usize) -> Result<()> {
            self.standing_states
                .lock()
                .expect("lock standing_states")
                .push(active_count);
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn one_shot_fires_once_auto_disables_and_updates_standing_state() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("schedules.json");
        let clock = TestClock::new("2026-06-01T10:00:00Z");
        let sink = Arc::new(MockSink::default());

        let engine = ScheduleEngine::load(store_path.clone(), clock.clone(), sink.clone())
            .expect("load engine");
        assert_eq!(sink.standing_states(), Vec::<usize>::new());

        let cancel = CancellationToken::new();
        let handle = engine.spawn_loop(cancel.clone());

        let fire_at_ms = clock.now_ms() + 10_000;
        let schedule = engine
            .add(
                Trigger::OneShot { fire_at_ms },
                "Check deploy",
                Some("session-1".into()),
                None,
            )
            .expect("add one-shot");
        assert_eq!(sink.standing_states(), vec![1]);

        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        let enqueued = sink.enqueued();
        assert_eq!(enqueued.len(), 1);
        assert_eq!(enqueued[0].prompt, "Check deploy");
        assert_eq!(enqueued[0].session_id.as_deref(), Some("session-1"));
        assert_eq!(enqueued[0].source.as_deref(), Some("schedule:schedule-1"));
        assert!(enqueued[0].wake_if_idle);

        assert_eq!(sink.standing_states(), vec![1, 0]);

        let persisted = load_store(&store_path).expect("reload store");
        assert_eq!(persisted.schedules.len(), 1);
        assert_eq!(persisted.schedules[0].id, schedule.id);
        assert!(!persisted.schedules[0].enabled);
        assert_eq!(persisted.schedules[0].fire_count, 1);
        assert!(persisted.schedules[0].last_fired_at_ms.is_some());
        assert_eq!(persisted.schedules[0].next_fire_at_ms, None);

        // Advancing further does not fire again.
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        assert_eq!(sink.enqueued().len(), 1);

        cancel.cancel();
        handle.await.expect("join engine");
    }

    #[tokio::test(start_paused = true)]
    async fn interval_and_cron_skip_misfires_after_sleep_without_catchup_storm() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("schedules.json");
        let clock = TestClock::new("2026-06-01T10:00:00Z");
        let sink = Arc::new(MockSink::default());

        let engine = ScheduleEngine::load(store_path.clone(), clock.clone(), sink.clone())
            .expect("load engine");
        let cancel = CancellationToken::new();
        let handle = engine.spawn_loop(cancel.clone());

        _ = engine
            .add(
                Trigger::Interval { every_secs: 30 },
                "Heartbeat",
                None,
                None,
            )
            .expect("add interval");
        _ = engine
            .add(
                Trigger::Cron {
                    expr: "*/5 * * * *".into(),
                    tz: "UTC".into(),
                },
                "Cron check",
                None,
                None,
            )
            .expect("add cron");

        // Simulate 2-hour laptop sleep before the first 30s tick completes.
        clock.jump_wall_clock(2 * 60 * 60 * 1_000);
        tokio::time::advance(Duration::from_secs(30)).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        // Misfire policy = skip: neither job fires a catch-up storm!
        assert_eq!(
            sink.enqueued(),
            Vec::new(),
            "expected no catch-up fires after 2h sleep"
        );

        let now = clock.now_ms();
        let persisted = load_store(&store_path).expect("reload store");
        for schedule in &persisted.schedules {
            assert!(schedule.enabled);
            assert!(
                schedule.next_fire_at_ms.expect("next fire") > now,
                "next_fire_at_ms for {} should advance past now",
                schedule.id
            );
        }

        // Next regular 30s tick fires normally once.
        tokio::time::advance(Duration::from_secs(30)).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert_eq!(sink.enqueued().len(), 1);
        assert_eq!(sink.enqueued()[0].prompt, "Heartbeat");

        cancel.cancel();
        handle.await.expect("join engine");
    }

    #[tokio::test(start_paused = true)]
    async fn standing_state_emits_on_startup_pause_resume_and_cancel() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("schedules.json");
        let clock = TestClock::new("2026-06-01T10:00:00Z");

        let sink1 = Arc::new(MockSink::default());
        let engine1 =
            ScheduleEngine::load(store_path.clone(), clock.clone(), sink1.clone()).expect("load 1");
        let schedule = engine1
            .add(Trigger::Interval { every_secs: 60 }, "Ping", None, None)
            .expect("add");
        assert_eq!(sink1.standing_states(), vec![1]);

        _ = engine1.pause(&schedule.id).expect("pause");
        assert_eq!(sink1.standing_states(), vec![1, 0]);

        _ = engine1.resume(&schedule.id).expect("resume");
        assert_eq!(sink1.standing_states(), vec![1, 0, 1]);

        // Reloading from disk with an enabled schedule emits initial standing_state(1).
        let sink2 = Arc::new(MockSink::default());
        let engine2 = ScheduleEngine::load(store_path, clock, sink2.clone()).expect("load 2");
        assert_eq!(sink2.standing_states(), vec![1]);

        _ = engine2.cancel(&schedule.id).expect("cancel");
        assert_eq!(sink2.standing_states(), vec![1, 0]);
    }
}
