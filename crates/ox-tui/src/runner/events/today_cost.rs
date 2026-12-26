use std::sync::Arc;
use std::time::Duration;

use ox_core::plugin::{PluginClient, PluginError, RPC_METHOD_NOT_FOUND, StatsSummaryParams};
use tokio::time::Instant;

use crate::app::App;
use crate::runner::state::{TodayCostOutcome, TodayCostTracker};
use crate::runner::{BackgroundEvent, LoopState};

const TODAY_COST_TIMEOUT: Duration = Duration::from_secs(2);

pub(in crate::runner) fn request_today_cost_refresh(app: &mut App, state: &mut LoopState) {
    let tracker = &mut state.today_cost;
    if !app.statusline().needs_today_cost() {
        clear_today_cost(app, tracker);
        return;
    }

    let Some(client) = find_healthy_stats_summary_plugin(app) else {
        clear_today_cost(app, tracker);
        return;
    };

    if tracker.in_flight {
        tracker.pending_refresh = true;
        return;
    }

    tracker.in_flight = true;
    tracker.pending_refresh = false;
    let generation = tracker.generation;
    let tx = state.background_tx.clone();
    tokio::spawn(async move {
        let timeout_ms = u64::try_from(TODAY_COST_TIMEOUT.as_millis()).unwrap_or(u64::MAX);
        let params = StatsSummaryParams::default();
        let result =
            match tokio::time::timeout(TODAY_COST_TIMEOUT, client.stats_summary(&params)).await {
                Ok(outcome) => outcome,
                Err(_) => Err(PluginError::Timeout(timeout_ms)),
            };
        _ = tx.send(BackgroundEvent::TodayCost(TodayCostOutcome {
            generation,
            result,
        }));
    });
}

pub(in crate::runner) fn handle_plugin_lifecycle_today_cost(
    is_restarted: bool,
    is_unavailable: bool,
    app: &mut App,
    state: &mut LoopState,
) {
    if is_restarted {
        request_today_cost_refresh(app, state);
    } else if is_unavailable && find_healthy_stats_summary_plugin(app).is_none() {
        clear_today_cost(app, &mut state.today_cost);
    }
}

pub(in crate::runner) fn today_rollover_deadline(
    app: &App,
    tracker: &TodayCostTracker,
) -> Option<Instant> {
    if !app.statusline().needs_today_cost() {
        return None;
    }
    let resets_at_ms = tracker.resets_at_ms?;
    let remaining_ms = resets_at_ms.saturating_sub(app.wall_clock_now_ms()).max(0);
    let duration = Duration::from_millis(u64::try_from(remaining_ms).unwrap_or(u64::MAX));
    Instant::now().checked_add(duration)
}

pub(in crate::runner) fn handle_today_cost_rollover(app: &mut App, state: &mut LoopState) {
    state.today_cost.resets_at_ms = None;
    request_today_cost_refresh(app, state);
}

pub(super) fn apply_today_cost_outcome(
    app: &mut App,
    state: &mut LoopState,
    outcome: TodayCostOutcome,
) {
    state.today_cost.in_flight = false;
    if outcome.generation == state.today_cost.generation {
        match outcome.result {
            Ok(today) => {
                app.set_today_cost_usd(today.cost_usd);
                let now_ms = app.wall_clock_now_ms();
                state.today_cost.resets_at_ms =
                    today.resets_at_ms.filter(|&resets_at| resets_at > now_ms);
            }
            Err(
                PluginError::Rpc {
                    code: RPC_METHOD_NOT_FOUND,
                    ..
                }
                | PluginError::Unavailable { .. },
            ) => {
                app.set_today_cost_usd(None);
                state.today_cost.resets_at_ms = None;
            }
            Err(err) => {
                tracing::debug!(error = %err, "stats/summary RPC failed, retaining previous spend");
            }
        }
    }
    if std::mem::take(&mut state.today_cost.pending_refresh) {
        request_today_cost_refresh(app, state);
    }
}

fn clear_today_cost(app: &mut App, tracker: &mut TodayCostTracker) {
    app.set_today_cost_usd(None);
    tracker.resets_at_ms = None;
    tracker.pending_refresh = false;
    tracker.generation = tracker.generation.wrapping_add(1);
}

fn find_healthy_stats_summary_plugin(app: &App) -> Option<Arc<PluginClient>> {
    app.plugins()
        .iter()
        .find(|client| {
            client.manifest().capabilities.stats_summary && !app.is_client_unavailable(client)
        })
        .cloned()
}
