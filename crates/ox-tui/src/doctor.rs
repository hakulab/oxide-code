//! Domain-agnostic diagnostic report types and async runner trait for the `/doctor` overlay.

use anyhow::Result;
use async_trait::async_trait;

/// Outcome severity for a single diagnostic check rendered by `/doctor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoctorCheckStatus {
    /// Check passed with no issues.
    Pass,
    /// Check completed with non-fatal warnings.
    Warn,
    /// Check failed and requires attention.
    Fail,
}

/// Result of a single diagnostic check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorCheck {
    /// Stable identifier for this check (e.g. `"config"`, `"environment"`).
    pub name: String,
    /// Overall check status.
    pub status: DoctorCheckStatus,
    /// One-line summary of the check outcome.
    pub summary: String,
    /// Supporting detail lines shown when expanded.
    pub details: Vec<String>,
}

/// Complete diagnostic report displayed inside the `/doctor` inspector overlay.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DoctorReport {
    /// Ordered list of diagnostic check results.
    pub checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    /// Returns `(pass, warn, fail)` counts across all checks.
    #[must_use]
    pub fn counts(&self) -> (usize, usize, usize) {
        let mut pass = 0;
        let mut warn = 0;
        let mut fail = 0;
        for check in &self.checks {
            match check.status {
                DoctorCheckStatus::Pass => pass += 1,
                DoctorCheckStatus::Warn => warn += 1,
                DoctorCheckStatus::Fail => fail += 1,
            }
        }
        (pass, warn, fail)
    }
}

/// Async diagnostic collector invoked by `/doctor` off the TUI event loop.
#[async_trait]
pub trait DoctorRunner: Send + Sync {
    async fn run(&self) -> Result<DoctorReport>;
}
