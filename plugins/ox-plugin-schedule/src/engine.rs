//! Single-task timer engine with misfire handling, prompt enqueueing, and standing-state reporting.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use jiff::Timestamp;
use ox_jsonrpc::{PeerHandle, RpcError};
use ox_protocol::plugin::{
    HOST_METHOD_ENQUEUE_PROMPT, HOST_METHOD_LOG, HOST_METHOD_STANDING_STATE,
    HostEnqueuePromptParams, HostEnqueuePromptResult, HostLogLevel, HostLogParams,
    HostStandingStateParams,
};
use ox_sys::sync::lock_unpoisoned;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::cron::{CronExpr, resolve_timezone};
use crate::store::{
    Schedule, ScheduleFile, Trigger, acquire_store_lock, load_store, next_schedule_id, save_store,
};

/// Maximum delay past `fire_at_ms` within which a one-shot timer still fires (5 minutes).
pub(crate) const ONE_SHOT_GRACE_WINDOW_MS: i64 = 5 * 60 * 1_000;

/// Maximum delay past `next_fire_at_ms` within which a recurring job fires instead of skipping
/// missed occurrences (60 seconds).
pub(crate) const RECURRING_MISFIRE_GRACE_MS: i64 = 60 * 1_000;

/// Upper bound on a single `sleep_until` interval (60 seconds) so far-future schedules cannot
/// overflow `tokio::time::Instant` and wall-clock drift after host suspend is detected promptly.
const MAX_SLEEP_MS: u64 = 60_000;

/// Bounded wait before retrying a due-schedule claim after a store lock, reload, or save failure.
const STORE_ERROR_RETRY_DELAY: Duration = Duration::from_secs(5);

/// Lock timeout for synchronous RPC mutations, kept below the server's 2s shutdown drain timeout.
const RPC_LOCK_TIMEOUT: Duration = Duration::from_secs(1);

/// Lock timeout for background timer claims executed on `spawn_blocking`.
const TIMER_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// Wall-clock source for schedule timing in Unix epoch milliseconds.
pub(crate) trait Clock: Send + Sync + 'static {
    /// Returns the current Unix epoch timestamp in milliseconds.
    fn now_ms(&self) -> i64;
}

/// Production wall-clock backed by [`jiff::Timestamp::now`].
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        Timestamp::now().as_millisecond()
    }
}

/// Outbound host callback sink used by [`ScheduleEngine`].
pub(crate) trait HostSink: Send + Sync + 'static {
    /// Enqueues a due schedule prompt into the target host session.
    fn enqueue_prompt(
        &self,
        params: HostEnqueuePromptParams,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<HostEnqueuePromptResult, RpcError>> + Send + '_>>;

    /// Reports the current number of active standing schedules to the host.
    fn standing_state(&self, active_count: usize) -> Result<()>;

    /// Emits a diagnostic log message to the host via `host/log`.
    fn log(&self, level: HostLogLevel, message: String);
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
        self.send_notification_serialize(
            HOST_METHOD_STANDING_STATE,
            &HostStandingStateParams { active_count },
        )
        .context("failed to send host/standing_state notification")
    }

    fn log(&self, level: HostLogLevel, message: String) {
        _ = self.send_notification_serialize(
            HOST_METHOD_LOG,
            &HostLogParams {
                level,
                message,
                target: Some("ox-plugin-schedule".to_owned()),
            },
        );
    }
}

struct EngineState {
    store_path: PathBuf,
    workspace: Option<String>,
    file: ScheduleFile,
    last_reported_active_count: usize,
    generation: u64,
}

/// Shared scheduler engine owning persisted state and the timer wake signal.
pub(crate) struct ScheduleEngine {
    state: Mutex<EngineState>,
    notify: Notify,
    #[cfg(test)]
    tick_notify: Notify,
    clock: Arc<dyn Clock>,
    sink: Arc<dyn HostSink>,
}

impl ScheduleEngine {
    /// Loads persisted schedules from `store_path` without workspace filtering.
    #[cfg(test)]
    pub(crate) fn load(
        store_path: PathBuf,
        clock: Arc<dyn Clock>,
        sink: Arc<dyn HostSink>,
        prior_active_count: usize,
    ) -> Result<Arc<Self>> {
        Self::load_with_workspace(store_path, None, clock, sink, prior_active_count)
    }

    /// Loads persisted schedules from `store_path` scoped to `workspace` and emits
    /// `host/standing_state` whenever the loaded active count differs from `prior_active_count`
    /// (on initial startup, pass `0`).
    pub(crate) fn load_with_workspace(
        store_path: PathBuf,
        workspace: Option<String>,
        clock: Arc<dyn Clock>,
        sink: Arc<dyn HostSink>,
        prior_active_count: usize,
    ) -> Result<Arc<Self>> {
        let _lock = acquire_store_lock(&store_path, RPC_LOCK_TIMEOUT)?;
        let mut file = load_store(&store_path)?;
        let now = clock.now_ms();
        let mut mutated = false;

        for schedule in &mut file.schedules {
            if matches_workspace(schedule, workspace.as_deref())
                && schedule.enabled
                && schedule.next_fire_at_ms.is_none()
            {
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

        let active = active_count(&file.schedules, workspace.as_deref());
        if active != prior_active_count {
            _ = sink.standing_state(active);
        }

        Ok(Arc::new(Self {
            state: Mutex::new(EngineState {
                store_path,
                workspace,
                file,
                last_reported_active_count: active,
                generation: 0,
            }),
            notify: Notify::new(),
            #[cfg(test)]
            tick_notify: Notify::new(),
            clock,
            sink,
        }))
    }

    #[cfg(test)]
    pub(crate) fn tick_notify(&self) -> &Notify {
        &self.tick_notify
    }

    /// Returns the most recently reported active standing schedule count.
    pub(crate) fn last_reported_active_count(&self) -> usize {
        lock_unpoisoned(&self.state).last_reported_active_count
    }

    /// Returns the current clock timestamp in Unix epoch milliseconds.
    pub(crate) fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    /// Lists schedules visible to this engine's workspace, optionally including disabled ones.
    pub(crate) fn list(&self, include_disabled: bool) -> Vec<Schedule> {
        let state = lock_unpoisoned(&self.state);
        let file = load_store(&state.store_path).unwrap_or_else(|_| state.file.clone());
        let workspace = state.workspace.as_deref();
        file.schedules
            .into_iter()
            .filter(|schedule| {
                matches_workspace(schedule, workspace) && (include_disabled || schedule.enabled)
            })
            .collect()
    }

    /// Lists schedules belonging to `session_id`, optionally including disabled ones.
    pub(crate) fn list_for_session(
        &self,
        session_id: &str,
        include_disabled: bool,
    ) -> Vec<Schedule> {
        self.list(include_disabled)
            .into_iter()
            .filter(|schedule| schedule.session_id.as_deref() == Some(session_id))
            .collect()
    }

    /// Creates, persists, and arms a new schedule.
    pub(crate) fn add(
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

        self.mutate_and_persist(|schedules, workspace| {
            let id = next_schedule_id(schedules);
            let schedule_workspace = workspace
                .map(str::to_owned)
                .or_else(|| cwd.as_deref().map(canonicalize_best_effort_string));
            let schedule = Schedule {
                id,
                session_id,
                cwd,
                workspace: schedule_workspace,
                prompt,
                trigger,
                enabled: true,
                next_fire_at_ms: Some(next_fire),
                last_fired_at_ms: None,
                fire_count: 0,
                created_at_ms: now,
            };
            schedules.push(schedule.clone());
            Ok(schedule)
        })
    }

    /// Pauses an existing schedule by ID.
    pub(crate) fn pause(&self, id: &str) -> Result<Schedule> {
        self.mutate_and_persist(|schedules, workspace| {
            let Some(schedule) = schedules
                .iter_mut()
                .find(|s| s.id == id && matches_workspace(s, workspace))
            else {
                bail!("schedule `{id}` not found");
            };
            schedule.enabled = false;
            schedule.next_fire_at_ms = None;
            Ok(schedule.clone())
        })
    }

    /// Resumes a paused schedule by ID, recomputing its next fire timestamp.
    pub(crate) fn resume(&self, id: &str) -> Result<Schedule> {
        let now = self.clock.now_ms();
        self.mutate_and_persist(|schedules, workspace| {
            let Some(schedule) = schedules
                .iter_mut()
                .find(|s| s.id == id && matches_workspace(s, workspace))
            else {
                bail!("schedule `{id}` not found");
            };
            let next_fire = compute_next_fire(&schedule.trigger, now)?;
            schedule.enabled = true;
            schedule.next_fire_at_ms = Some(next_fire);
            Ok(schedule.clone())
        })
    }

    /// Cancels and removes any schedule by ID (used by human `/schedule cancel`).
    pub(crate) fn cancel(&self, id: &str) -> Result<Schedule> {
        self.mutate_and_persist(|schedules, workspace| {
            let Some(idx) = schedules
                .iter()
                .position(|s| s.id == id && matches_workspace(s, workspace))
            else {
                bail!("schedule `{id}` not found");
            };
            Ok(schedules.remove(idx))
        })
    }

    /// Cancels and removes a schedule by ID only if it belongs to `session_id` (used by model
    /// tools to enforce cross-session isolation).
    pub(crate) fn cancel_for_session(&self, id: &str, session_id: &str) -> Result<Schedule> {
        self.mutate_and_persist(|schedules, workspace| {
            let Some(idx) = schedules.iter().position(|s| {
                s.id == id
                    && s.session_id.as_deref() == Some(session_id)
                    && matches_workspace(s, workspace)
            }) else {
                bail!("schedule `{id}` not found in session `{session_id}`");
            };
            Ok(schedules.remove(idx))
        })
    }

    /// Spawns the single background timer loop that sleeps until the earliest due schedule (capped
    /// at [`MAX_SLEEP_MS`]), waking immediately on store mutations or `cancel`.
    pub(crate) fn spawn_loop(self: &Arc<Self>, cancel: CancellationToken) -> JoinHandle<()> {
        let engine = Arc::clone(self);
        tokio::spawn(async move {
            engine.run_loop(cancel).await;
        })
    }

    fn mutate_and_persist<T>(
        &self,
        mutate: impl FnOnce(&mut Vec<Schedule>, Option<&str>) -> Result<T>,
    ) -> Result<T> {
        let mut state = lock_unpoisoned(&self.state);
        let _lock = acquire_store_lock(&state.store_path, RPC_LOCK_TIMEOUT)?;
        let mut file = load_store(&state.store_path)?;
        let workspace = state.workspace.as_deref();
        let output = mutate(&mut file.schedules, workspace)?;

        save_store(&state.store_path, &file)?;
        state.file = file;
        state.generation = state.generation.wrapping_add(1);

        self.sync_standing_state(&mut state);
        drop(state);

        self.notify.notify_one();
        Ok(output)
    }

    async fn run_loop(&self, cancel: CancellationToken) {
        loop {
            if cancel.is_cancelled() {
                break;
            }

            let earliest_due = {
                let state = lock_unpoisoned(&self.state);
                let workspace = state.workspace.as_deref();
                state
                    .file
                    .schedules
                    .iter()
                    .filter(|schedule| matches_workspace(schedule, workspace) && schedule.enabled)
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
                let wait_ms = u64::try_from(due_ms - now)
                    .unwrap_or(MAX_SLEEP_MS)
                    .min(MAX_SLEEP_MS);
                let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    () = self.notify.notified() => continue,
                    () = tokio::time::sleep_until(deadline) => continue,
                }
            }

            // Drain any pre-claim permit so error backoff wakes only on new mutations.
            let mut notified = std::pin::pin!(self.notify.notified());
            if notified.as_mut().enable() {
                notified.set(self.notify.notified());
                _ = notified.as_mut().enable();
            }

            let Ok(due_prompts) = self.collect_and_advance_due(now).await else {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    () = &mut notified => continue,
                    () = tokio::time::sleep(STORE_ERROR_RETRY_DELAY) => continue,
                }
            };

            for params in due_prompts {
                if cancel.is_cancelled() {
                    return;
                }
                let source = params.source.as_deref().unwrap_or("schedule").to_owned();
                let session_id = params.session_id.as_deref().unwrap_or("<none>").to_owned();
                match self.sink.enqueue_prompt(params, cancel.clone()).await {
                    Ok(res) if !res.accepted => {
                        let delivery = res.delivery;
                        self.sink.log(
                            HostLogLevel::Warn,
                            format!(
                                "scheduled prompt was not accepted by host (source={source}, session_id={session_id}, delivery={delivery:?})"
                            ),
                        );
                    }
                    Ok(_) => {}
                    Err(err) => {
                        let message = &err.message;
                        self.sink.log(
                            HostLogLevel::Warn,
                            format!("failed to enqueue scheduled prompt: {message}"),
                        );
                    }
                }
            }

            if !cancel.is_cancelled() {
                let mut state = lock_unpoisoned(&self.state);
                self.sync_standing_state(&mut state);
            }
        }
    }

    async fn collect_and_advance_due(
        &self,
        now: i64,
    ) -> std::result::Result<Vec<HostEnqueuePromptParams>, ()> {
        let (store_path, workspace, gen_before) = {
            let state = lock_unpoisoned(&self.state);
            (
                state.store_path.clone(),
                state.workspace.clone(),
                state.generation,
            )
        };

        let outcome = tokio::task::spawn_blocking(move || {
            collect_and_advance_due_blocking(&store_path, workspace.as_deref(), now)
        })
        .await;

        let (file, to_fire) = match outcome {
            Ok(Ok(result)) => result,
            Ok(Err(message)) => {
                self.sink.log(HostLogLevel::Warn, message);
                return Err(());
            }
            Err(err) => {
                self.sink.log(
                    HostLogLevel::Warn,
                    format!("schedule store worker failed: {err}"),
                );
                return Err(());
            }
        };

        let mut state = lock_unpoisoned(&self.state);
        if state.generation == gen_before {
            state.file = file;
        } else {
            match load_store(&state.store_path) {
                Ok(latest) => state.file = latest,
                Err(err) => {
                    self.sink.log(
                        HostLogLevel::Warn,
                        format!(
                            "failed to refresh schedule store after concurrent mutation: {err:#}"
                        ),
                    );
                }
            }
        }
        drop(state);
        #[cfg(test)]
        self.tick_notify.notify_waiters();
        Ok(to_fire)
    }

    fn sync_standing_state(&self, state: &mut EngineState) {
        let active = active_count(&state.file.schedules, state.workspace.as_deref());
        if active != state.last_reported_active_count {
            state.last_reported_active_count = active;
            _ = self.sink.standing_state(active);
        }
    }
}

/// Canonicalizes `path` with best-effort resolution, falling back to its raw string form.
pub(crate) fn canonicalize_best_effort_string(path: &Path) -> String {
    ox_sys::fs::canonicalize_best_effort(path)
        .unwrap_or_else(|| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// Adds `secs` (converted to milliseconds) to `base_ms` with overflow checking.
pub(crate) fn checked_add_secs_ms(base_ms: i64, secs: u64) -> Result<i64> {
    let delta_ms = i64::try_from(secs)
        .ok()
        .and_then(|s| s.checked_mul(1_000))
        .context("duration overflow")?;
    base_ms
        .checked_add(delta_ms)
        .context("fire timestamp overflow")
}

/// Validates `trigger` and computes its next firing timestamp strictly after `now_ms`.
pub(crate) fn compute_next_fire(trigger: &Trigger, now_ms: i64) -> Result<i64> {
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
            checked_add_secs_ms(now_ms, *every_secs)
        }

        Trigger::Cron { expr, tz } => {
            let parsed = CronExpr::parse(expr)?;
            let (zone, _) = resolve_timezone(tz.as_deref())?;
            parsed.next_fire_after(now_ms, &zone).with_context(|| {
                format!("cron expression `{expr}` has no future firing date within 8 years")
            })
        }
    }
}

fn collect_and_advance_due_blocking(
    store_path: &Path,
    workspace: Option<&str>,
    now: i64,
) -> std::result::Result<(ScheduleFile, Vec<HostEnqueuePromptParams>), String> {
    let _lock = acquire_store_lock(store_path, TIMER_LOCK_TIMEOUT)
        .map_err(|err| format!("failed to lock schedule store before firing: {err:#}"))?;
    let mut file = load_store(store_path)
        .map_err(|err| format!("failed to reload schedule store before firing: {err:#}"))?;

    let mut to_fire = Vec::new();
    let mut mutated = false;

    for schedule in &mut file.schedules {
        if !matches_workspace(schedule, workspace) {
            continue;
        }
        let Some(due_ms) = schedule.next_fire_at_ms else {
            continue;
        };
        if !schedule.enabled || due_ms > now {
            continue;
        }

        mutated = true;
        let lag_ms = now.saturating_sub(due_ms);

        let grace_ms = match &schedule.trigger {
            Trigger::OneShot { .. } => {
                schedule.enabled = false;
                schedule.next_fire_at_ms = None;
                ONE_SHOT_GRACE_WINDOW_MS
            }

            Trigger::Interval { every_secs } => {
                let every_ms = i64::try_from(*every_secs)
                    .unwrap_or(i64::MAX / 1_000)
                    .saturating_mul(1_000)
                    .max(1_000);
                let steps = lag_ms / every_ms + 1;
                schedule.next_fire_at_ms =
                    Some(due_ms.saturating_add(steps.saturating_mul(every_ms)));
                every_ms.min(RECURRING_MISFIRE_GRACE_MS)
            }

            Trigger::Cron { expr, tz } => {
                let next = CronExpr::parse(expr)
                    .ok()
                    .zip(resolve_timezone(tz.as_deref()).ok())
                    .and_then(|(parsed, (zone, _))| parsed.next_fire_after(now, &zone));
                if let Some(next_ms) = next {
                    schedule.next_fire_at_ms = Some(next_ms);
                } else {
                    schedule.enabled = false;
                    schedule.next_fire_at_ms = None;
                }
                RECURRING_MISFIRE_GRACE_MS
            }
        };

        if lag_ms <= grace_ms {
            schedule.last_fired_at_ms = Some(now);
            schedule.fire_count = schedule.fire_count.saturating_add(1);
            to_fire.push(build_enqueue_params(schedule));
        }
    }

    if mutated {
        save_store(store_path, &file)
            .map_err(|err| format!("failed to persist schedule store: {err:#}"))?;
    }

    Ok((file, to_fire))
}

fn matches_workspace(schedule: &Schedule, workspace: Option<&str>) -> bool {
    match (schedule.workspace.as_deref(), workspace) {
        (Some(schedule_ws), Some(engine_ws)) => schedule_ws == engine_ws,
        (None, _) | (_, None) => true,
    }
}

fn active_count(schedules: &[Schedule], workspace: Option<&str>) -> usize {
    schedules
        .iter()
        .filter(|schedule| matches_workspace(schedule, workspace) && schedule.enabled)
        .count()
}

fn build_enqueue_params(schedule: &Schedule) -> HostEnqueuePromptParams {
    let id = &schedule.id;
    HostEnqueuePromptParams {
        prompt: schedule.prompt.clone(),
        session_id: schedule.session_id.clone(),
        source: Some(format!("schedule:{id}")),
        wake_if_idle: true,
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::{Arc, Mutex};

    use anyhow::Result;
    use jiff::Timestamp;
    use ox_jsonrpc::RpcError;
    use ox_protocol::plugin::{
        EnqueueDelivery, HostEnqueuePromptParams, HostEnqueuePromptResult, HostLogLevel,
    };
    use ox_sys::sync::lock_unpoisoned;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    use super::{Clock, HostSink};

    pub(crate) struct TestClock {
        base_ms: i64,
        start: tokio::time::Instant,
        offset_ms: AtomicI64,
    }

    impl TestClock {
        pub(crate) fn new(iso: &str) -> Arc<Self> {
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

        pub(crate) fn jump_wall_clock(&self, delta_ms: i64) {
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
    pub(crate) struct MockSink {
        enqueued: Mutex<Vec<HostEnqueuePromptParams>>,
        standing_states: Mutex<Vec<usize>>,
        logs: Mutex<Vec<(HostLogLevel, String)>>,
        enqueue_error: Mutex<Option<String>>,
        enqueue_result: Mutex<Option<HostEnqueuePromptResult>>,
        notify: Notify,
    }

    impl MockSink {
        pub(crate) fn enqueued(&self) -> Vec<HostEnqueuePromptParams> {
            lock_unpoisoned(&self.enqueued).clone()
        }

        pub(crate) fn standing_states(&self) -> Vec<usize> {
            lock_unpoisoned(&self.standing_states).clone()
        }

        pub(crate) fn logs(&self) -> Vec<(HostLogLevel, String)> {
            lock_unpoisoned(&self.logs).clone()
        }

        pub(crate) fn set_enqueue_error(&self, message: Option<String>) {
            *lock_unpoisoned(&self.enqueue_error) = message;
        }

        pub(crate) fn set_enqueue_result(&self, result: Option<HostEnqueuePromptResult>) {
            *lock_unpoisoned(&self.enqueue_result) = result;
        }

        pub(crate) fn notify(&self) -> &Notify {
            &self.notify
        }
    }

    impl HostSink for MockSink {
        fn enqueue_prompt(
            &self,
            params: HostEnqueuePromptParams,
            _cancel: CancellationToken,
        ) -> Pin<Box<dyn Future<Output = Result<HostEnqueuePromptResult, RpcError>> + Send + '_>>
        {
            if let Some(err) = lock_unpoisoned(&self.enqueue_error).clone() {
                self.notify.notify_waiters();
                return Box::pin(async move { Err(RpcError::internal_error(err)) });
            }
            lock_unpoisoned(&self.enqueued).push(params);
            let result =
                (*lock_unpoisoned(&self.enqueue_result)).unwrap_or(HostEnqueuePromptResult {
                    accepted: true,
                    delivery: EnqueueDelivery::StartedTurn,
                });
            self.notify.notify_waiters();
            Box::pin(async move { Ok(result) })
        }

        fn standing_state(&self, active_count: usize) -> Result<()> {
            lock_unpoisoned(&self.standing_states).push(active_count);
            self.notify.notify_waiters();
            Ok(())
        }

        fn log(&self, level: HostLogLevel, message: String) {
            lock_unpoisoned(&self.logs).push((level, message));
            self.notify.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use jiff::Timestamp;
    use ox_protocol::plugin::{EnqueueDelivery, HostEnqueuePromptResult, HostLogLevel};
    use tempfile::TempDir;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    use super::test_support::{MockSink, TestClock};
    use super::{
        Clock as _, ONE_SHOT_GRACE_WINDOW_MS, ScheduleEngine, canonicalize_best_effort_string,
    };
    use crate::store::{Trigger, load_store};

    const WAIT_TIMEOUT: Duration = Duration::from_secs(5);

    async fn wait_for(notify: &Notify, cond: impl Fn() -> bool) {
        let wait = async {
            loop {
                let mut notified = std::pin::pin!(notify.notified());
                _ = notified.as_mut().enable();
                if cond() {
                    return;
                }
                notified.await;
            }
        };
        tokio::time::timeout(WAIT_TIMEOUT, wait)
            .await
            .expect("timed out waiting for schedule notification");
    }

    async fn wait_for_either(first: &Notify, second: &Notify, cond: impl Fn() -> bool) {
        let wait = async {
            loop {
                let mut n1 = std::pin::pin!(first.notified());
                let mut n2 = std::pin::pin!(second.notified());
                _ = n1.as_mut().enable();
                _ = n2.as_mut().enable();
                if cond() {
                    return;
                }
                tokio::select! {
                    () = n1 => {}
                    () = n2 => {}
                }
            }
        };
        tokio::time::timeout(WAIT_TIMEOUT, wait)
            .await
            .expect("timed out waiting for schedule notification");
    }

    #[tokio::test(start_paused = true)]
    async fn one_shot_fires_once_auto_disables_and_updates_standing_state() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("schedules.json");
        let clock = TestClock::new("2026-06-01T10:00:00Z");
        let sink = Arc::new(MockSink::default());

        let engine = ScheduleEngine::load(store_path.clone(), clock.clone(), sink.clone(), 0)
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
        wait_for(sink.notify(), || {
            !sink.enqueued().is_empty() && sink.standing_states().len() == 2
        })
        .await;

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

        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        assert_eq!(sink.enqueued().len(), 1);

        cancel.cancel();
        handle.await.expect("join engine");
    }

    #[tokio::test(start_paused = true)]
    async fn one_shot_grace_window_fires_within_limit_and_skips_past_limit() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("schedules.json");
        let clock = TestClock::new("2026-06-01T10:00:00Z");
        let sink = Arc::new(MockSink::default());

        let engine = ScheduleEngine::load(store_path.clone(), clock.clone(), sink.clone(), 0)
            .expect("load engine");
        let cancel = CancellationToken::new();
        let handle = engine.spawn_loop(cancel.clone());

        // Within grace window: due at +10s, wall clock jumps +3m before waking.
        let due_within = clock.now_ms() + 10_000;
        _ = engine
            .add(
                Trigger::OneShot {
                    fire_at_ms: due_within,
                },
                "Late but within grace",
                None,
                None,
            )
            .expect("add within grace");
        clock.jump_wall_clock(3 * 60 * 1_000);
        tokio::time::advance(Duration::from_secs(10)).await;
        wait_for(sink.notify(), || {
            !sink.enqueued().is_empty() && sink.standing_states().len() == 2
        })
        .await;
        assert_eq!(sink.enqueued().len(), 1);
        assert_eq!(sink.enqueued()[0].prompt, "Late but within grace");

        // Beyond grace window: due at +10s, wall clock jumps past ONE_SHOT_GRACE_WINDOW_MS.
        let due_expired = clock.now_ms() + 10_000;
        let expired = engine
            .add(
                Trigger::OneShot {
                    fire_at_ms: due_expired,
                },
                "Expired one-shot",
                None,
                None,
            )
            .expect("add expired");
        clock.jump_wall_clock(ONE_SHOT_GRACE_WINDOW_MS + 60_000);
        tokio::time::advance(Duration::from_secs(10)).await;
        wait_for(engine.tick_notify(), || {
            load_store(&store_path)
                .ok()
                .and_then(|f| f.schedules.into_iter().find(|s| s.id == expired.id))
                .is_some_and(|s| !s.enabled)
        })
        .await;

        assert_eq!(sink.enqueued().len(), 1);
        let persisted = load_store(&store_path).expect("reload store");
        let expired_row = persisted
            .schedules
            .iter()
            .find(|s| s.id == expired.id)
            .expect("expired row");
        assert!(!expired_row.enabled);
        assert_eq!(expired_row.fire_count, 0);
        assert_eq!(expired_row.last_fired_at_ms, None);

        cancel.cancel();
        handle.await.expect("join engine");
    }

    #[tokio::test(start_paused = true)]
    async fn cron_fires_on_schedule_and_advances_next_fire() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("schedules.json");
        let clock = TestClock::new("2026-06-01T10:00:00Z");
        let sink = Arc::new(MockSink::default());

        let engine = ScheduleEngine::load(store_path.clone(), clock.clone(), sink.clone(), 0)
            .expect("load engine");
        let cancel = CancellationToken::new();
        let handle = engine.spawn_loop(cancel.clone());

        let schedule = engine
            .add(
                Trigger::Cron {
                    expr: "*/5 * * * *".into(),
                    tz: Some("UTC".into()),
                },
                "Every 5 min",
                Some("session-cron".into()),
                None,
            )
            .expect("add cron");
        let expected_first = "2026-06-01T10:05:00Z"
            .parse::<Timestamp>()
            .expect("ts")
            .as_millisecond();
        let expected_second = "2026-06-01T10:10:00Z"
            .parse::<Timestamp>()
            .expect("ts")
            .as_millisecond();
        assert_eq!(schedule.next_fire_at_ms, Some(expected_first));

        // Advance 5 minutes in 60s chunks (matching capped sleep_until).
        for _ in 0..5 {
            tokio::time::advance(Duration::from_secs(60)).await;
            tokio::task::yield_now().await;
        }
        wait_for(sink.notify(), || !sink.enqueued().is_empty()).await;

        assert_eq!(sink.enqueued().len(), 1);
        assert_eq!(sink.enqueued()[0].prompt, "Every 5 min");

        let persisted = load_store(&store_path).expect("reload store");
        assert_eq!(persisted.schedules[0].fire_count, 1);
        assert_eq!(
            persisted.schedules[0].next_fire_at_ms,
            Some(expected_second)
        );

        cancel.cancel();
        handle.await.expect("join engine");
    }

    #[tokio::test(start_paused = true)]
    async fn earlier_schedule_preempts_existing_sleep_and_far_future_does_not_panic() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("schedules.json");
        let clock = TestClock::new("2026-06-01T10:00:00Z");
        let sink = Arc::new(MockSink::default());

        let engine =
            ScheduleEngine::load(store_path, clock.clone(), sink.clone(), 0).expect("load engine");
        let cancel = CancellationToken::new();
        let handle = engine.spawn_loop(cancel.clone());

        // Arm a far-future schedule (year 3000) to confirm capped sleep never overflows Instant.
        let far_future_ms = "3000-01-01T00:00:00Z"
            .parse::<Timestamp>()
            .expect("ts")
            .as_millisecond();
        _ = engine
            .add(
                Trigger::OneShot {
                    fire_at_ms: far_future_ms,
                },
                "Millennium check",
                None,
                None,
            )
            .expect("add far future");
        tokio::task::yield_now().await;

        // Add an earlier 5s schedule so notify preempts the capped sleep immediately.
        let soon_ms = clock.now_ms() + 5_000;
        _ = engine
            .add(
                Trigger::OneShot {
                    fire_at_ms: soon_ms,
                },
                "Preempted wake-up",
                None,
                None,
            )
            .expect("add soon");

        tokio::time::advance(Duration::from_secs(5)).await;
        wait_for(sink.notify(), || !sink.enqueued().is_empty()).await;

        let enqueued = sink.enqueued();
        assert_eq!(enqueued.len(), 1);
        assert_eq!(enqueued[0].prompt, "Preempted wake-up");

        cancel.cancel();
        handle.await.expect("join engine");
    }

    #[tokio::test(start_paused = true)]
    async fn interval_and_cron_skip_misfires_after_sleep_without_catchup_storm() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("schedules.json");
        let clock = TestClock::new("2026-06-01T10:00:00Z");
        let sink = Arc::new(MockSink::default());

        let engine = ScheduleEngine::load(store_path.clone(), clock.clone(), sink.clone(), 0)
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
                    tz: Some("UTC".into()),
                },
                "Cron check",
                None,
                None,
            )
            .expect("add cron");

        clock.jump_wall_clock(2 * 60 * 60 * 1_000);
        tokio::time::advance(Duration::from_secs(30)).await;
        let now = clock.now_ms();
        wait_for(engine.tick_notify(), || {
            load_store(&store_path).is_ok_and(|f| {
                f.schedules
                    .iter()
                    .all(|s| s.next_fire_at_ms.is_some_and(|ts| ts > now))
            })
        })
        .await;

        assert_eq!(
            sink.enqueued(),
            Vec::new(),
            "expected no catch-up fires after 2h sleep"
        );

        let persisted = load_store(&store_path).expect("reload store");
        for schedule in &persisted.schedules {
            assert!(schedule.enabled);
            assert!(
                schedule.next_fire_at_ms.expect("next fire") > now,
                "next_fire_at_ms for {} should advance past now",
                schedule.id
            );
        }

        tokio::time::advance(Duration::from_secs(30)).await;
        wait_for(sink.notify(), || !sink.enqueued().is_empty()).await;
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
        let engine1 = ScheduleEngine::load(store_path.clone(), clock.clone(), sink1.clone(), 0)
            .expect("load 1");
        let schedule = engine1
            .add(Trigger::Interval { every_secs: 60 }, "Ping", None, None)
            .expect("add");
        assert_eq!(sink1.standing_states(), vec![1]);

        _ = engine1.pause(&schedule.id).expect("pause");
        assert_eq!(sink1.standing_states(), vec![1, 0]);

        _ = engine1.resume(&schedule.id).expect("resume");
        assert_eq!(sink1.standing_states(), vec![1, 0, 1]);

        let sink2 = Arc::new(MockSink::default());
        let engine2 = ScheduleEngine::load(store_path, clock, sink2.clone(), 0).expect("load 2");
        assert_eq!(sink2.standing_states(), vec![1]);

        _ = engine2.cancel(&schedule.id).expect("cancel");
        assert_eq!(sink2.standing_states(), vec![1, 0]);
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_engines_preserve_each_others_schedules_and_never_double_fire() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("schedules.json");
        let clock = TestClock::new("2026-06-01T10:00:00Z");
        let sink_a = Arc::new(MockSink::default());
        let sink_b = Arc::new(MockSink::default());

        let engine_a = ScheduleEngine::load_with_workspace(
            store_path.clone(),
            Some("/ws/shared".to_owned()),
            clock.clone(),
            sink_a.clone(),
            0,
        )
        .expect("load a");
        let engine_b = ScheduleEngine::load_with_workspace(
            store_path.clone(),
            Some("/ws/shared".to_owned()),
            clock.clone(),
            sink_b.clone(),
            0,
        )
        .expect("load b");

        // Adding through two separate engines sharing a store must not clobber either entry.
        let fire_at_ms = clock.now_ms() + 10_000;
        let schedule_a = engine_a
            .add(
                Trigger::OneShot { fire_at_ms },
                "From engine A",
                Some("session-a".into()),
                None,
            )
            .expect("add a");
        let schedule_b = engine_b
            .add(
                Trigger::OneShot {
                    fire_at_ms: fire_at_ms + 60_000,
                },
                "From engine B",
                Some("session-b".into()),
                None,
            )
            .expect("add b");
        assert_ne!(schedule_a.id, schedule_b.id);

        let persisted = load_store(&store_path).expect("reload store");
        assert_eq!(persisted.schedules.len(), 2);

        // Reload a third engine so both engine_a and engine_c hold the due schedule in memory,
        // then advance past its fire time and verify only one engine claims and fires it.
        let sink_c = Arc::new(MockSink::default());
        let engine_c = ScheduleEngine::load_with_workspace(
            store_path.clone(),
            Some("/ws/shared".to_owned()),
            clock.clone(),
            sink_c.clone(),
            0,
        )
        .expect("load c");

        let cancel = CancellationToken::new();
        let handle_a = engine_a.spawn_loop(cancel.clone());
        let handle_c = engine_c.spawn_loop(cancel.clone());

        tokio::time::advance(Duration::from_secs(10)).await;
        wait_for_either(sink_a.notify(), sink_c.notify(), || {
            sink_a.enqueued().len() + sink_c.enqueued().len() > 0
        })
        .await;
        wait_for_either(engine_a.tick_notify(), engine_c.tick_notify(), || {
            load_store(&store_path)
                .ok()
                .and_then(|f| f.schedules.into_iter().find(|s| s.id == schedule_a.id))
                .is_some_and(|s| !s.enabled)
        })
        .await;

        let total_fires = sink_a.enqueued().len() + sink_c.enqueued().len();
        assert_eq!(
            total_fires, 1,
            "shared due schedule must fire once across concurrent engines"
        );

        let after_fire = load_store(&store_path).expect("reload after fire");
        let fired = after_fire
            .schedules
            .iter()
            .find(|s| s.id == schedule_a.id)
            .expect("schedule_a present");
        assert_eq!(fired.fire_count, 1);
        assert!(!fired.enabled);

        cancel.cancel();
        handle_a.await.expect("join a");
        handle_c.await.expect("join c");
    }

    #[tokio::test(start_paused = true)]
    async fn workspace_scoped_engines_isolate_firing_and_standing_state() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("schedules.json");
        let clock = TestClock::new("2026-06-01T10:00:00Z");

        let sink_ws1 = Arc::new(MockSink::default());
        let engine_ws1 = ScheduleEngine::load_with_workspace(
            store_path.clone(),
            Some("/ws/one".to_owned()),
            clock.clone(),
            sink_ws1.clone(),
            0,
        )
        .expect("load ws1");

        let fire_at_ms = clock.now_ms() + 10_000;
        let ws1_schedule = engine_ws1
            .add(
                Trigger::OneShot { fire_at_ms },
                "Workspace one job",
                Some("session-1".into()),
                None,
            )
            .expect("add ws1");
        assert_eq!(sink_ws1.standing_states(), vec![1]);

        let sink_ws2 = Arc::new(MockSink::default());
        let engine_ws2 = ScheduleEngine::load_with_workspace(
            store_path.clone(),
            Some("/ws/two".to_owned()),
            clock.clone(),
            sink_ws2.clone(),
            0,
        )
        .expect("load ws2");
        assert_eq!(
            sink_ws2.standing_states(),
            Vec::<usize>::new(),
            "workspace two must not report workspace one's active schedule"
        );
        assert_eq!(engine_ws2.list(true), Vec::new());

        // Cross-workspace mutations must be rejected.
        assert!(engine_ws2.pause(&ws1_schedule.id).is_err());
        assert!(engine_ws2.resume(&ws1_schedule.id).is_err());
        assert!(engine_ws2.cancel(&ws1_schedule.id).is_err());
        assert!(
            engine_ws2
                .cancel_for_session(&ws1_schedule.id, "session-1")
                .is_err()
        );

        let cancel = CancellationToken::new();
        let handle_ws2 = engine_ws2.spawn_loop(cancel.clone());

        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert_eq!(
            sink_ws2.enqueued(),
            Vec::new(),
            "workspace two must not fire workspace one's due schedule"
        );

        cancel.cancel();
        handle_ws2.await.expect("join ws2");

        // Legacy schedules without a workspace remain visible and fireable from scoped engines.
        let legacy_sink = Arc::new(MockSink::default());
        let legacy_engine = ScheduleEngine::load(store_path.clone(), clock.clone(), legacy_sink, 0)
            .expect("load legacy");
        let legacy_fire_at = clock.now_ms() + 10_000;
        let legacy = legacy_engine
            .add(
                Trigger::OneShot {
                    fire_at_ms: legacy_fire_at,
                },
                "Legacy unscoped job",
                None,
                None,
            )
            .expect("add legacy");
        assert_eq!(legacy.workspace, None);

        let sink_ws3 = Arc::new(MockSink::default());
        let engine_ws3 = ScheduleEngine::load_with_workspace(
            store_path,
            Some("/ws/three".to_owned()),
            clock,
            sink_ws3.clone(),
            0,
        )
        .expect("load ws3");
        assert_eq!(sink_ws3.standing_states(), vec![1]);
        assert_eq!(engine_ws3.list(true).len(), 1);
        assert_eq!(engine_ws3.list(true)[0].id, legacy.id);

        let cancel_ws3 = CancellationToken::new();
        let handle_ws3 = engine_ws3.spawn_loop(cancel_ws3.clone());
        tokio::time::advance(Duration::from_secs(10)).await;
        wait_for(sink_ws3.notify(), || !sink_ws3.enqueued().is_empty()).await;
        assert_eq!(sink_ws3.enqueued().len(), 1);
        assert_eq!(sink_ws3.enqueued()[0].prompt, "Legacy unscoped job");

        cancel_ws3.cancel();
        handle_ws3.await.expect("join ws3");
    }

    #[tokio::test(start_paused = true)]
    async fn store_and_enqueue_errors_log_warnings_and_back_off() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("schedules.json");
        let clock = TestClock::new("2026-06-01T10:00:00Z");
        let sink = Arc::new(MockSink::default());

        let engine = ScheduleEngine::load(store_path.clone(), clock.clone(), sink.clone(), 0)
            .expect("load engine");
        let fire_at_ms = clock.now_ms() + 10_000;
        _ = engine
            .add(
                Trigger::OneShot { fire_at_ms },
                "Failing store job",
                None,
                None,
            )
            .expect("add");

        // Corrupt the store on disk before the schedule becomes due.
        std::fs::write(&store_path, "{ corrupt json").expect("corrupt store");

        let cancel = CancellationToken::new();
        let handle = engine.spawn_loop(cancel.clone());

        tokio::time::advance(Duration::from_secs(10)).await;
        wait_for(sink.notify(), || !sink.logs().is_empty()).await;

        // One warning is logged without enqueuing, and advancing 2s stays in backoff.
        assert_eq!(sink.enqueued(), Vec::new());
        let logs_after_first = sink.logs();
        assert_eq!(logs_after_first.len(), 1);
        assert_eq!(logs_after_first[0].0, HostLogLevel::Warn);
        assert!(
            logs_after_first[0]
                .1
                .contains("failed to reload schedule store")
        );

        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            sink.logs().len(),
            1,
            "store error backoff must prevent busy-looping"
        );

        cancel.cancel();
        handle.await.expect("join corrupt loop");

        // Now verify a failed enqueue_prompt logs a Warn notification.
        let store_path2 = dir.path().join("schedules-enqueue.json");
        let sink2 = Arc::new(MockSink::default());
        sink2.set_enqueue_error(Some("host unavailable".to_owned()));
        let engine2 =
            ScheduleEngine::load(store_path2, clock.clone(), sink2.clone(), 0).expect("load 2");
        let fire_at_ms2 = clock.now_ms() + 5_000;
        _ = engine2
            .add(
                Trigger::OneShot {
                    fire_at_ms: fire_at_ms2,
                },
                "Failing enqueue job",
                None,
                None,
            )
            .expect("add 2");

        let cancel2 = CancellationToken::new();
        let handle2 = engine2.spawn_loop(cancel2.clone());
        tokio::time::advance(Duration::from_secs(5)).await;
        wait_for(sink2.notify(), || !sink2.logs().is_empty()).await;

        let logs2 = sink2.logs();
        assert_eq!(logs2.len(), 1);
        assert_eq!(logs2[0].0, HostLogLevel::Warn);
        assert!(logs2[0].1.contains("host unavailable"));

        cancel2.cancel();
        handle2.await.expect("join enqueue loop");

        // Verify a rejected (accepted: false) enqueue_prompt response logs a Warn notification.
        let store_path3 = dir.path().join("schedules-rejected.json");
        let sink3 = Arc::new(MockSink::default());
        sink3.set_enqueue_result(Some(HostEnqueuePromptResult {
            accepted: false,
            delivery: EnqueueDelivery::SessionNotFound,
        }));
        let engine3 =
            ScheduleEngine::load(store_path3, clock.clone(), sink3.clone(), 0).expect("load 3");
        let fire_at_ms3 = clock.now_ms() + 5_000;
        _ = engine3
            .add(
                Trigger::OneShot {
                    fire_at_ms: fire_at_ms3,
                },
                "Rejected enqueue job",
                Some("missing-session".into()),
                None,
            )
            .expect("add 3");

        let cancel3 = CancellationToken::new();
        let handle3 = engine3.spawn_loop(cancel3.clone());
        tokio::time::advance(Duration::from_secs(5)).await;
        wait_for(sink3.notify(), || !sink3.logs().is_empty()).await;

        let logs3 = sink3.logs();
        assert_eq!(logs3.len(), 1);
        assert_eq!(logs3[0].0, HostLogLevel::Warn);
        assert!(logs3[0].1.contains("missing-session"));
        assert!(logs3[0].1.contains("SessionNotFound"));

        cancel3.cancel();
        handle3.await.expect("join rejected loop");
    }

    #[tokio::test(start_paused = true)]
    async fn add_records_canonical_session_cwd_and_global_engine_serves_all_workspaces() {
        let dir = TempDir::new().expect("tempdir");
        let store_path = dir.path().join("schedules.json");
        let ws_a = dir.path().join("ws_a");
        let ws_b = dir.path().join("ws_b");
        std::fs::create_dir_all(&ws_a).expect("create ws_a");
        std::fs::create_dir_all(&ws_b).expect("create ws_b");
        let ws_a_link = dir.path().join("ws_a_link");
        std::os::unix::fs::symlink(&ws_a, &ws_a_link).expect("symlink ws_a");

        let clock = TestClock::new("2026-06-01T10:00:00Z");
        let sink_global = Arc::new(MockSink::default());
        let global_engine = ScheduleEngine::load_with_workspace(
            store_path.clone(),
            None,
            clock.clone(),
            sink_global.clone(),
            0,
        )
        .expect("load global");

        let fire_a = clock.now_ms() + 10_000;
        let fire_b = clock.now_ms() + 10_000;
        let schedule_a = global_engine
            .add(
                Trigger::OneShot { fire_at_ms: fire_a },
                "Job in A",
                Some("session-a".into()),
                Some(ws_a_link),
            )
            .expect("add a");
        let schedule_b = global_engine
            .add(
                Trigger::OneShot { fire_at_ms: fire_b },
                "Job in B",
                Some("session-b".into()),
                Some(ws_b.clone()),
            )
            .expect("add b");

        assert_eq!(
            schedule_a.workspace.as_deref(),
            Some(canonicalize_best_effort_string(&ws_a).as_str())
        );
        assert_eq!(
            schedule_b.workspace.as_deref(),
            Some(canonicalize_best_effort_string(&ws_b).as_str())
        );
        assert_eq!(sink_global.standing_states(), vec![1, 2]);
        assert_eq!(global_engine.list(true).len(), 2);

        // Workspace-scoped engines keep their own workspace even when a caller supplies a
        // differing `cwd`.
        let scoped_sink = Arc::new(MockSink::default());
        let scoped_ws = canonicalize_best_effort_string(&ws_a);
        let scoped_engine = ScheduleEngine::load_with_workspace(
            dir.path().join("scoped.json"),
            Some(scoped_ws.clone()),
            clock.clone(),
            scoped_sink,
            0,
        )
        .expect("load scoped");
        let scoped_schedule = scoped_engine
            .add(
                Trigger::OneShot { fire_at_ms: fire_a },
                "Scoped job",
                Some("session-scoped".into()),
                Some(ws_b),
            )
            .expect("add scoped");
        assert_eq!(
            scoped_schedule.workspace.as_deref(),
            Some(scoped_ws.as_str())
        );
        assert_eq!(scoped_engine.list(true).len(), 1);

        // A freshly started global engine sees both workspaces' schedules on startup and fires
        // both when due.
        let sink_restarted = Arc::new(MockSink::default());
        let restarted_global =
            ScheduleEngine::load_with_workspace(store_path, None, clock, sink_restarted.clone(), 0)
                .expect("load restarted global");
        assert_eq!(sink_restarted.standing_states(), vec![2]);
        assert_eq!(restarted_global.list(true).len(), 2);

        let cancel = CancellationToken::new();
        let handle = restarted_global.spawn_loop(cancel.clone());
        tokio::time::advance(Duration::from_secs(10)).await;
        wait_for(sink_restarted.notify(), || {
            sink_restarted.enqueued().len() == 2 && sink_restarted.standing_states().len() == 2
        })
        .await;

        let prompts: Vec<String> = sink_restarted
            .enqueued()
            .into_iter()
            .map(|p| p.prompt)
            .collect();
        assert_eq!(prompts, vec!["Job in A", "Job in B"]);
        assert_eq!(sink_restarted.standing_states(), vec![2, 0]);

        cancel.cancel();
        handle.await.expect("join restarted global");
    }
}
