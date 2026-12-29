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
            None => min_duration(mul_pow2(self.base, attempt), self.max),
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

    /// Computes the delay for zero-based `attempt` using a deterministic `jitter_unit` sample in
    /// `[0.0, 1.0]`.
    #[must_use]
    pub fn delay_with_jitter(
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
        base.mul_f64(scale).min(cap)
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

    const fn effective_max_retry_after(&self) -> Duration {
        match self.max_retry_after {
            Some(cap) => cap,
            None => self.max,
        }
    }
}

const DEFAULT_SECONDS_BACKOFF: BackoffPolicy =
    BackoffPolicy::new(Duration::from_secs(1), Duration::from_secs(u64::MAX));

/// Computes the exponential backoff delay for zero-based `attempt`: `1s`, `2s`, `4s`, ...
///
/// Saturates at `u64::MAX` seconds for large attempt indices.
#[must_use]
pub const fn exponential_backoff(attempt: usize) -> Duration {
    DEFAULT_SECONDS_BACKOFF.base_delay(attempt, None)
}

/// Builds a fixed-size schedule of exponential backoff delays (`1s`, `2s`, `4s`, ...).
#[must_use]
pub const fn exponential_backoff_schedule<const N: usize>() -> [Duration; N] {
    DEFAULT_SECONDS_BACKOFF.schedule()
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

const fn mul_pow2(base: Duration, attempt: usize) -> Duration {
    if base.is_zero() {
        return Duration::ZERO;
    }
    let steps = if attempt < 64 { attempt } else { 64 };
    let mut result = base;
    let mut i = 0;
    while i < steps {
        result = result.saturating_add(result);
        i += 1;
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

    use super::{BackoffPolicy, exponential_backoff, exponential_backoff_schedule};

    #[test]
    fn exponential_backoff_doubles_per_attempt_and_saturates() {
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
            assert_eq!(exponential_backoff(attempt), expected, "attempt={attempt}");
        }

        assert_eq!(
            exponential_backoff_schedule::<5>(),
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
    }
}
