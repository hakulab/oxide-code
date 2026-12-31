//! Per-rule, per-session circuit breaker to bound repeated guard evaluation failures.

use std::collections::HashMap;
use std::time::Duration;

use tokio::time::Instant;

/// Number of consecutive rule failures required to trip the circuit open.
pub(crate) const DEFAULT_CIRCUIT_FAILURE_THRESHOLD: u32 = 4;

/// Cooldown window before an open circuit allows a single half-open probe.
pub(crate) const DEFAULT_CIRCUIT_COOLDOWN: Duration = Duration::from_secs(60);

/// Composite key isolating circuit state by compiled rule index and session identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct CircuitKey {
    pub(crate) rule_index: usize,
    pub(crate) session_key: String,
}

impl CircuitKey {
    pub(crate) fn new(rule_index: usize, session_id: Option<&str>) -> Self {
        Self {
            rule_index,
            session_key: session_id.unwrap_or_default().to_owned(),
        }
    }
}

/// Decision returned by [`RuleCircuitBreaker::check`] before evaluating a guard rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CircuitCheck {
    /// Circuit is closed or ready for a half-open probe so evaluation should proceed.
    Allow,
    /// Circuit is open and cooling down, short-circuiting without calling the host.
    Open {
        /// Remaining cooldown duration until the next half-open probe.
        remaining: Duration,
        /// Consecutive failures recorded before tripping.
        failures: u32,
        /// Redacted summary of the most recent failure.
        last_reason: String,
    },
}

/// Outcome returned by [`RuleCircuitBreaker::record_failure`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CircuitTrip {
    /// Failure was counted, but the circuit remains closed.
    Counted { failures: u32 },
    /// Circuit transitioned to (or re-entered) the open state.
    Tripped { failures: u32, cooldown: Duration },
}

#[derive(Debug, Clone)]
enum CircuitState {
    Closed {
        consecutive_failures: u32,
        last_failure_at: Instant,
    },
    Open {
        opened_at: Instant,
        failures: u32,
        last_reason: String,
    },
    HalfOpen {
        failures: u32,
        last_reason: String,
        probe_in_flight: bool,
    },
}

/// Tracks consecutive failures per `(rule_index, session_key)` and short-circuits repeated
/// failures until a cooldown elapses and a half-open probe succeeds.
#[derive(Debug)]
pub(crate) struct RuleCircuitBreaker {
    failure_threshold: u32,
    cooldown: Duration,
    entries: HashMap<CircuitKey, CircuitState>,
}

impl Default for RuleCircuitBreaker {
    fn default() -> Self {
        Self::new(DEFAULT_CIRCUIT_FAILURE_THRESHOLD, DEFAULT_CIRCUIT_COOLDOWN)
    }
}

impl RuleCircuitBreaker {
    /// Creates a circuit breaker with the given failure threshold (clamped to at least `1`) and
    /// cooldown duration.
    pub(crate) fn new(failure_threshold: u32, cooldown: Duration) -> Self {
        Self {
            failure_threshold: failure_threshold.max(1),
            cooldown,
            entries: HashMap::new(),
        }
    }

    /// Creates an empty circuit breaker with the same threshold and cooldown settings.
    pub(crate) fn fresh(&self) -> Self {
        Self::new(self.failure_threshold, self.cooldown)
    }

    /// Releases an in-flight half-open probe when the probing evaluation was cancelled.
    pub(crate) fn release_probe(&mut self, key: &CircuitKey) {
        if let Some(CircuitState::HalfOpen {
            probe_in_flight, ..
        }) = self.entries.get_mut(key)
        {
            *probe_in_flight = false;
        }
    }

    /// Checks whether evaluation for `key` should proceed at `now`.
    pub(crate) fn check(&mut self, key: &CircuitKey, now: Instant) -> CircuitCheck {
        let Some(state) = self.entries.get_mut(key) else {
            return CircuitCheck::Allow;
        };

        match state {
            CircuitState::Closed { .. } => CircuitCheck::Allow,
            CircuitState::HalfOpen {
                failures,
                last_reason,
                probe_in_flight,
            } => {
                if *probe_in_flight {
                    CircuitCheck::Open {
                        remaining: Duration::ZERO,
                        failures: *failures,
                        last_reason: last_reason.clone(),
                    }
                } else {
                    *probe_in_flight = true;
                    CircuitCheck::Allow
                }
            }
            CircuitState::Open {
                opened_at,
                failures,
                last_reason,
            } => {
                let elapsed = now.saturating_duration_since(*opened_at);
                if elapsed >= self.cooldown {
                    let probe_failures = *failures;
                    let probe_reason = last_reason.clone();
                    *state = CircuitState::HalfOpen {
                        failures: probe_failures,
                        last_reason: probe_reason,
                        probe_in_flight: true,
                    };
                    CircuitCheck::Allow
                } else {
                    CircuitCheck::Open {
                        remaining: self.cooldown.saturating_sub(elapsed),
                        failures: *failures,
                        last_reason: last_reason.clone(),
                    }
                }
            }
        }
    }

    /// Records a successful evaluation, closing and resetting any open or half-open state.
    pub(crate) fn record_success(&mut self, key: &CircuitKey) {
        _ = self.entries.remove(key);
    }

    /// Records a failed evaluation with redacted `reason` at `now`, tripping or re-opening the
    /// circuit when the threshold is reached or a half-open probe fails.
    pub(crate) fn record_failure(
        &mut self,
        key: &CircuitKey,
        reason: String,
        now: Instant,
    ) -> CircuitTrip {
        let (failures, force_open) = match self.entries.remove(key) {
            None => (1, false),
            Some(CircuitState::Closed {
                consecutive_failures,
                ..
            }) => (consecutive_failures.saturating_add(1), false),
            Some(CircuitState::HalfOpen { failures, .. } | CircuitState::Open { failures, .. }) => {
                (failures.saturating_add(1), true)
            }
        };

        self.prune_expired(now);

        let (state, trip) = if force_open || failures >= self.failure_threshold {
            (
                CircuitState::Open {
                    opened_at: now,
                    failures,
                    last_reason: reason,
                },
                CircuitTrip::Tripped {
                    failures,
                    cooldown: self.cooldown,
                },
            )
        } else {
            (
                CircuitState::Closed {
                    consecutive_failures: failures,
                    last_failure_at: now,
                },
                CircuitTrip::Counted { failures },
            )
        };

        _ = self.entries.insert(key.clone(), state);
        trip
    }

    fn prune_expired(&mut self, now: Instant) {
        // Retain entries past `cooldown` so `Open -> HalfOpen` probes at `opened_at + cooldown`
        // are not wiped before they can run.
        let stale_ttl = self.cooldown.saturating_mul(2);
        self.entries.retain(|_, state| match state {
            CircuitState::Closed {
                last_failure_at, ..
            } => now.saturating_duration_since(*last_failure_at) < stale_ttl,
            CircuitState::Open { opened_at, .. } => {
                now.saturating_duration_since(*opened_at) < stale_ttl
            }
            CircuitState::HalfOpen { .. } => true,
        });
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::Instant;

    use super::{
        CircuitCheck, CircuitKey, CircuitTrip, DEFAULT_CIRCUIT_COOLDOWN,
        DEFAULT_CIRCUIT_FAILURE_THRESHOLD, RuleCircuitBreaker,
    };

    #[test]
    fn trips_after_threshold_short_circuits_probes_after_cooldown_and_resets_on_success() {
        let mut breaker = RuleCircuitBreaker::default();
        let key = CircuitKey::new(0, Some("session-1"));
        let other_session = CircuitKey::new(0, Some("session-2"));
        let t0 = Instant::now();

        assert_eq!(breaker.check(&key, t0), CircuitCheck::Allow);
        for attempt in 1..DEFAULT_CIRCUIT_FAILURE_THRESHOLD {
            assert_eq!(
                breaker.record_failure(&key, format!("timeout {attempt}"), t0),
                CircuitTrip::Counted { failures: attempt }
            );
            assert_eq!(breaker.check(&key, t0), CircuitCheck::Allow);
        }

        let trip_reason = format!("timeout {DEFAULT_CIRCUIT_FAILURE_THRESHOLD}");
        assert_eq!(
            breaker.record_failure(&key, trip_reason.clone(), t0),
            CircuitTrip::Tripped {
                failures: DEFAULT_CIRCUIT_FAILURE_THRESHOLD,
                cooldown: DEFAULT_CIRCUIT_COOLDOWN,
            }
        );

        assert_eq!(breaker.check(&other_session, t0), CircuitCheck::Allow);

        let t_mid = t0 + Duration::from_secs(20);
        assert_eq!(
            breaker.check(&key, t_mid),
            CircuitCheck::Open {
                remaining: Duration::from_secs(40),
                failures: DEFAULT_CIRCUIT_FAILURE_THRESHOLD,
                last_reason: trip_reason,
            }
        );

        let t_probe = t0 + DEFAULT_CIRCUIT_COOLDOWN;
        assert_eq!(breaker.check(&key, t_probe), CircuitCheck::Allow);

        let probe_failures = DEFAULT_CIRCUIT_FAILURE_THRESHOLD + 1;
        let probe_reason = format!("timeout {probe_failures}");
        assert_eq!(
            breaker.record_failure(&key, probe_reason.clone(), t_probe),
            CircuitTrip::Tripped {
                failures: probe_failures,
                cooldown: DEFAULT_CIRCUIT_COOLDOWN,
            }
        );
        assert_eq!(
            breaker.check(&key, t_probe + Duration::from_secs(10)),
            CircuitCheck::Open {
                remaining: Duration::from_secs(50),
                failures: probe_failures,
                last_reason: probe_reason,
            }
        );

        let t_recover = t_probe + DEFAULT_CIRCUIT_COOLDOWN;
        assert_eq!(breaker.check(&key, t_recover), CircuitCheck::Allow);
        breaker.record_success(&key);
        assert_eq!(breaker.check(&key, t_recover), CircuitCheck::Allow);
        assert_eq!(
            breaker.record_failure(&key, "fresh failure".into(), t_recover),
            CircuitTrip::Counted { failures: 1 }
        );
    }

    #[test]
    fn fresh_clears_open_circuits_while_preserving_settings() {
        let mut breaker = RuleCircuitBreaker::new(1, Duration::from_secs(60));
        let key = CircuitKey::new(2, None);
        let now = Instant::now();

        assert_eq!(
            breaker.record_failure(&key, "err".into(), now),
            CircuitTrip::Tripped {
                failures: 1,
                cooldown: Duration::from_secs(60),
            }
        );
        assert!(matches!(
            breaker.check(&key, now),
            CircuitCheck::Open { .. }
        ));

        let mut fresh = breaker.fresh();
        assert_eq!(fresh.check(&key, now), CircuitCheck::Allow);
        assert_eq!(
            fresh.record_failure(&key, "err 2".into(), now),
            CircuitTrip::Tripped {
                failures: 1,
                cooldown: Duration::from_secs(60),
            }
        );
    }

    #[test]
    fn half_open_allows_only_one_concurrent_probe_and_releases_on_cancel() {
        let mut breaker = RuleCircuitBreaker::new(1, Duration::from_secs(60));
        let key = CircuitKey::new(0, Some("s1"));
        let t0 = Instant::now();

        _ = breaker.record_failure(&key, "boom".into(), t0);
        let t_probe = t0 + Duration::from_secs(60);

        assert_eq!(breaker.check(&key, t_probe), CircuitCheck::Allow);
        assert_eq!(
            breaker.check(&key, t_probe),
            CircuitCheck::Open {
                remaining: Duration::ZERO,
                failures: 1,
                last_reason: "boom".into(),
            }
        );

        breaker.release_probe(&key);
        assert_eq!(breaker.check(&key, t_probe), CircuitCheck::Allow);
    }

    #[test]
    fn record_failure_prunes_expired_entries_while_keeping_active_ones() {
        let cooldown = Duration::from_secs(60);
        let mut breaker = RuleCircuitBreaker::new(2, cooldown);
        let stale_open = CircuitKey::new(0, Some("stale-open"));
        let stale_closed = CircuitKey::new(0, Some("stale-closed"));
        let half_open = CircuitKey::new(0, Some("half-open"));
        let active_open = CircuitKey::new(0, Some("active-open"));
        let fresh_key = CircuitKey::new(0, Some("fresh"));
        let t0 = Instant::now();

        _ = breaker.record_failure(&stale_open, "err 1".into(), t0);
        _ = breaker.record_failure(&stale_open, "err 2".into(), t0);
        _ = breaker.record_failure(&stale_closed, "err 1".into(), t0);
        _ = breaker.record_failure(&half_open, "err 1".into(), t0);
        _ = breaker.record_failure(&half_open, "err 2".into(), t0);

        // At `t0 + cooldown`, `Open` entries must survive so they can transition to `HalfOpen`.
        let t_cooldown = t0 + cooldown;
        _ = breaker.record_failure(&active_open, "err 1".into(), t_cooldown);
        _ = breaker.record_failure(&active_open, "err 2".into(), t_cooldown);
        assert!(breaker.entries.contains_key(&stale_open));
        assert_eq!(breaker.check(&half_open, t_cooldown), CircuitCheck::Allow);

        // Past the 2x cooldown stale TTL, stale entries are pruned while active and HalfOpen
        // entries remain.
        let t_stale = t0 + cooldown.saturating_mul(2);
        _ = breaker.record_failure(&fresh_key, "err 1".into(), t_stale);

        assert!(!breaker.entries.contains_key(&stale_open));
        assert!(!breaker.entries.contains_key(&stale_closed));
        assert!(breaker.entries.contains_key(&half_open));
        assert!(breaker.entries.contains_key(&active_open));
        assert!(breaker.entries.contains_key(&fresh_key));
    }
}
