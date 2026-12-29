//! Shared exponential backoff helpers for retrying transient failures.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Default maximum retry attempts for transient failures.
pub const DEFAULT_RETRY_ATTEMPTS: usize = 5;

/// Exponential backoff policy with configurable base delay, cap, `Retry-After` cap, and jitter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackoffPolicy {
    /// Delay for zero-based attempt `0`.
    pub base: Duration,
    /// Maximum delay for computed exponential backoff.
    pub max: Duration,
    /// Optional maximum delay honored from a server `Retry-After` hint (defaults to [`Self::max`]).
    pub max_retry_after: Option<Duration>,
    /// Whether to apply bounded jitter (±25% on computed backoff, 0% to +25% on `Retry-After`).
    pub jitter: bool,
}

impl BackoffPolicy {
    /// Creates an exponential backoff policy with `base` and `max` and jitter disabled.
    #[must_use]
    pub const fn new(base: Duration, max: Duration) -> Self {
        Self {
            base,
            max,
            max_retry_after: None,
            jitter: false,
        }
    }

    /// Overrides the maximum delay honored from a server `Retry-After` hint.
    #[must_use]
    pub const fn with_max_retry_after(mut self, max_retry_after: Duration) -> Self {
        self.max_retry_after = Some(max_retry_after);
        self
    }

    /// Enables bounded jitter on computed delays.
    #[must_use]
    pub const fn with_jitter(mut self) -> Self {
        self.jitter = true;
        self
    }

    /// Computes the base delay for zero-based `attempt` (`base * 2^attempt`) without jitter,
    /// preferring `retry_after` when provided.
    #[must_use]
    pub const fn base_delay(&self, attempt: usize, retry_after: Option<Duration>) -> Duration {
        match retry_after {
            Some(delay) => min_duration(delay, self.effective_max_retry_after()),
            None => mul_pow2(self.base, attempt, self.max),
        }
    }

    /// Computes the delay for zero-based `attempt`, applying bounded jitter when enabled.
    #[must_use]
    pub fn delay(&self, attempt: usize, retry_after: Option<Duration>) -> Duration {
        if self.jitter {
            self.delay_with_jitter(attempt, retry_after, random_jitter_unit())
        } else {
            self.base_delay(attempt, retry_after)
        }
    }

    /// Builds a fixed-size schedule of base exponential backoff delays (`0..N`) without jitter.
    #[must_use]
    pub const fn schedule<const N: usize>(&self) -> [Duration; N] {
        let mut schedule = [Duration::ZERO; N];
        let mut i = 0;
        while i < N {
            schedule[i] = self.base_delay(i, None);
            i += 1;
        }
        schedule
    }

    fn delay_with_jitter(
        &self,
        attempt: usize,
        retry_after: Option<Duration>,
        jitter_unit: f64,
    ) -> Duration {
        let base = self.base_delay(attempt, retry_after);
        if !self.jitter || base.is_zero() {
            return base;
        }
        let (min_scale, max_scale, cap) = if retry_after.is_some() {
            (1.0, 1.25, self.effective_max_retry_after())
        } else {
            (0.75, 1.25, self.max)
        };
        let scale = min_scale + jitter_unit.clamp(0.0, 1.0) * (max_scale - min_scale);
        Duration::try_from_secs_f64(base.as_secs_f64() * scale)
            .unwrap_or(cap)
            .min(cap)
    }

    const fn effective_max_retry_after(&self) -> Duration {
        match self.max_retry_after {
            Some(cap) => cap,
            None => self.max,
        }
    }
}

const fn min_duration(a: Duration, b: Duration) -> Duration {
    if a.as_secs() < b.as_secs()
        || (a.as_secs() == b.as_secs() && a.subsec_nanos() < b.subsec_nanos())
    {
        a
    } else {
        b
    }
}

const fn mul_pow2(base: Duration, attempt: usize, max: Duration) -> Duration {
    if base.is_zero() {
        return Duration::ZERO;
    }
    let mut result = min_duration(base, max);
    let mut remaining = attempt;
    while remaining > 0 {
        let next = result.saturating_add(result);
        if next.as_secs() > max.as_secs()
            || (next.as_secs() == max.as_secs() && next.subsec_nanos() >= max.subsec_nanos())
        {
            return max;
        }
        if next.as_secs() == result.as_secs() && next.subsec_nanos() == result.subsec_nanos() {
            return result;
        }
        result = next;
        remaining -= 1;
    }
    result
}

fn random_jitter_unit() -> f64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let hash = RandomState::new().hash_one(seq);
    let sample = u32::try_from(hash & u64::from(u32::MAX)).unwrap_or(0);
    f64::from(sample) / f64::from(u32::MAX)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::BackoffPolicy;

    #[test]
    fn backoff_policy_doubles_saturates_and_builds_schedule() {
        let uncapped = BackoffPolicy::new(Duration::from_secs(1), Duration::from_secs(u64::MAX));
        let cases = [
            (0, Duration::from_secs(1)),
            (1, Duration::from_secs(2)),
            (2, Duration::from_secs(4)),
            (3, Duration::from_secs(8)),
            (10, Duration::from_secs(1024)),
            (63, Duration::from_secs(1u64 << 63)),
            (64, Duration::from_secs(u64::MAX)),
            (usize::MAX, Duration::from_secs(u64::MAX)),
        ];

        for (attempt, expected) in cases {
            assert_eq!(
                uncapped.base_delay(attempt, None),
                expected,
                "attempt={attempt}"
            );
        }

        let subsecond = BackoffPolicy::new(Duration::from_nanos(1), Duration::MAX);
        assert_eq!(subsecond.base_delay(usize::MAX, None), Duration::MAX);

        let schedule_policy = BackoffPolicy::new(Duration::from_secs(1), Duration::from_secs(16));
        assert_eq!(
            schedule_policy.schedule::<5>(),
            [
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4),
                Duration::from_secs(8),
                Duration::from_secs(16),
            ]
        );
    }

    #[test]
    fn backoff_policy_caps_and_jitters_deterministically() {
        let policy = BackoffPolicy::new(Duration::from_secs(1), Duration::from_secs(60))
            .with_max_retry_after(Duration::from_secs(120))
            .with_jitter();

        assert_eq!(policy.base_delay(0, None), Duration::from_secs(1));
        assert_eq!(policy.base_delay(2, None), Duration::from_secs(4));
        assert_eq!(policy.base_delay(10, None), Duration::from_secs(60));
        assert_eq!(
            policy.base_delay(0, Some(Duration::from_secs(90))),
            Duration::from_secs(90)
        );
        assert_eq!(
            policy.base_delay(0, Some(Duration::from_secs(240))),
            Duration::from_secs(120)
        );

        assert_eq!(
            policy.delay_with_jitter(2, None, 0.0),
            Duration::from_secs(3)
        );
        assert_eq!(
            policy.delay_with_jitter(2, None, 0.5),
            Duration::from_secs(4)
        );
        assert_eq!(
            policy.delay_with_jitter(2, None, 1.0),
            Duration::from_secs(5)
        );
        assert_eq!(
            policy.delay_with_jitter(0, Some(Duration::from_secs(60)), 0.0),
            Duration::from_secs(60)
        );
        assert_eq!(
            policy.delay_with_jitter(0, Some(Duration::from_secs(60)), 1.0),
            Duration::from_secs(75)
        );
        assert_eq!(
            policy.delay_with_jitter(0, Some(Duration::from_secs(120)), 1.0),
            Duration::from_secs(120)
        );
        assert_eq!(
            policy.delay_with_jitter(2, None, f64::NAN),
            Duration::from_secs(60)
        );
    }
}
