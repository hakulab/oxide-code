//! Diagnostic report types, runner trait, and Markdown formatter for `/doctor`.

use std::fmt::{self, Write as _};

use async_trait::async_trait;

/// User-facing message emitted when `/doctor` diagnostics are unavailable in the active session.
pub const DOCTOR_UNAVAILABLE_MESSAGE: &str = "Doctor diagnostics are unavailable in this session.";

/// Formats a user-facing error message when a `/doctor` run fails.
#[must_use]
pub fn format_doctor_failed(err: impl fmt::Display) -> String {
    format!("Doctor diagnostics failed: {err}")
}

/// Status of an individual `/doctor` diagnostic check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoctorCheckStatus {
    Pass,
    Warn,
    Fail,
}

impl DoctorCheckStatus {
    /// Returns a concise uppercase status label for plain text and Markdown summaries.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
        }
    }
}

/// Outcome of a single `/doctor` diagnostic check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorCheck {
    pub name: String,
    pub status: DoctorCheckStatus,
    pub summary: String,
    pub details: Vec<String>,
}

/// Aggregated diagnostic report produced by a [`DoctorRunner`].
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

/// Async diagnostic collector invoked by `/doctor`.
#[async_trait]
pub trait DoctorRunner: Send + Sync {
    async fn run(&self) -> Result<DoctorReport, String>;
}

/// Formats `report` as a concise Markdown summary suitable for headless frontends such as ACP.
#[must_use]
pub fn format_doctor_report_markdown(report: &DoctorReport) -> String {
    let (pass, warn, fail) = report.counts();
    let mut out = String::new();
    _ = writeln!(
        out,
        "**Doctor**: {pass} passed, {warn} warnings, {fail} failed"
    );

    if report.checks.is_empty() {
        return out;
    }

    out.push('\n');
    for check in &report.checks {
        let status = check.status.label();
        let name = &check.name;
        let summary = &check.summary;
        _ = writeln!(out, "- **[{status}] {name}**: {summary}");
        for detail in &check.details {
            _ = writeln!(out, "  - {detail}");
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::{DoctorCheck, DoctorCheckStatus, DoctorReport, format_doctor_report_markdown};

    #[test]
    fn report_counts_and_markdown_format_pass_warn_and_fail() {
        let report = DoctorReport {
            checks: vec![
                DoctorCheck {
                    name: "config".into(),
                    status: DoctorCheckStatus::Pass,
                    summary: "Loaded config.toml".into(),
                    details: vec![],
                },
                DoctorCheck {
                    name: "plugins".into(),
                    status: DoctorCheckStatus::Warn,
                    summary: "1 plugin unavailable".into(),
                    details: vec!["plugin-a exited".into()],
                },
                DoctorCheck {
                    name: "provider".into(),
                    status: DoctorCheckStatus::Fail,
                    summary: "Missing API key".into(),
                    details: vec![],
                },
            ],
        };

        assert_eq!(report.counts(), (1, 1, 1));
        let md = format_doctor_report_markdown(&report);
        assert!(md.contains("**Doctor**: 1 passed, 1 warnings, 1 failed"));
        assert!(md.contains("- **[PASS] config**: Loaded config.toml"));
        assert!(md.contains("- **[WARN] plugins**: 1 plugin unavailable"));
        assert!(md.contains("  - plugin-a exited"));
        assert!(md.contains("- **[FAIL] provider**: Missing API key"));
    }
}
