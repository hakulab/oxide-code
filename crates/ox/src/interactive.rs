//! Interactive TUI chat and ACP stdio server entrypoints.

pub(crate) mod acp;
mod chat;
mod tui_config;

use async_trait::async_trait;
use ox_tui::{DoctorCheck, DoctorCheckStatus, DoctorReport, DoctorRunner};

use crate::doctor::{CheckStatus, DoctorArgs, collect_report};
#[cfg(test)]
use acp::AcpSessionFactory;
pub(crate) use acp::run_acp;
#[cfg(test)]
use chat::{ChatBuildOptions, attach_chat_session, build_chat_agent};
pub(crate) use chat::{build_daemon_tui_app, run_chat};
#[cfg(test)]
use tui_config::{resolve_theme, resolve_themes_dir, resolve_tui_preset};

struct WorkspaceDoctorRunner {
    args: DoctorArgs,
}

impl WorkspaceDoctorRunner {
    const fn new(args: DoctorArgs) -> Self {
        Self { args }
    }
}

#[async_trait]
impl DoctorRunner for WorkspaceDoctorRunner {
    async fn run(&self) -> Result<DoctorReport, String> {
        let report = collect_report(&self.args)
            .await
            .map_err(|err| format!("{err:#}"))?;
        let checks = report
            .checks
            .into_iter()
            .map(|check| DoctorCheck {
                name: check.name,
                status: match check.status {
                    CheckStatus::Pass => DoctorCheckStatus::Pass,
                    CheckStatus::Warn => DoctorCheckStatus::Warn,
                    CheckStatus::Fail => DoctorCheckStatus::Fail,
                },
                summary: check.summary,
                details: check.details,
            })
            .collect();
        Ok(DoctorReport { checks })
    }
}

#[cfg(test)]
mod tests;
