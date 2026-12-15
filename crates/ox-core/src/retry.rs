//! Shared exponential backoff helpers for retrying transient failures.

use std::time::Duration;

/// Default maximum retry attempts for transient failures.
pub const DEFAULT_RETRY_ATTEMPTS: usize = 3;

/// Computes the exponential backoff delay for zero-based `attempt`: `1s`, `2s`, `4s`, ...
///
/// Saturates at `u64::MAX` seconds for large attempt indices.
#[must_use]
pub const fn exponential_backoff(attempt: usize) -> Duration {
    let steps = if attempt < 64 { attempt } else { 64 };
    let mut secs: u64 = 1;
    let mut i = 0;
    while i < steps {
        secs = secs.saturating_mul(2);
        i += 1;
    }
    Duration::from_secs(secs)
}

/// Builds a fixed-size schedule of exponential backoff delays (`1s`, `2s`, `4s`, ...).
#[must_use]
pub const fn exponential_backoff_schedule<const N: usize>() -> [Duration; N] {
    let mut schedule = [Duration::ZERO; N];
    let mut i = 0;
    while i < N {
        schedule[i] = exponential_backoff(i);
        i += 1;
    }
    schedule
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{DEFAULT_RETRY_ATTEMPTS, exponential_backoff, exponential_backoff_schedule};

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
    }

    #[test]
    fn exponential_backoff_schedule_matches_default_retry_attempts() {
        let schedule: [Duration; DEFAULT_RETRY_ATTEMPTS] = exponential_backoff_schedule();
        assert_eq!(
            schedule,
            [
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4),
            ]
        );
    }
}
