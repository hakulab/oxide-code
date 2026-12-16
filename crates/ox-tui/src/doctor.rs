//! Domain-agnostic diagnostic report types and async runner trait for the `/doctor` overlay.

use anyhow::Result;
use async_trait::async_trait;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoctorCheckStatus {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorCheck {
    pub name: String,
    pub status: DoctorCheckStatus,
    pub summary: String,
    pub details: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DoctorReport {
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
