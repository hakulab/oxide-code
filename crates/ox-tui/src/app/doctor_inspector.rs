//! `/doctor` diagnostic report projection into [`InspectorState`].

use crossterm::event::KeyCode;
use ox_core::doctor::{
    DOCTOR_UNAVAILABLE_MESSAGE, DoctorCheckStatus, DoctorReport, format_doctor_failed,
};

use super::{App, AppAction, OverlayKind};
use crate::input::inspector::{
    InspectorAction, InspectorActionKind, InspectorItem, InspectorState, InspectorStatus,
};
use crate::input::overlay::Overlay;

/// Failure state recorded for the latest `/doctor` run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DoctorError {
    Unavailable,
    Failed(String),
}

/// Cached state for the in-TUI `/doctor` inspector overlay.
#[derive(Debug, Default)]
pub(super) struct DoctorInspectorState {
    pub(super) running: bool,
    pub(super) generation: u64,
    pub(super) report: Option<DoctorReport>,
    pub(super) error: Option<DoctorError>,
}

impl App {
    /// Opens the `/doctor` inspector overlay and returns the action to run diagnostics.
    pub fn open_doctor_overlay(&mut self) -> AppAction {
        let generation = self.begin_doctor_run();
        let state = self.build_doctor_inspector_state();
        self.open_overlay_with_kind(Overlay::inspector(state), OverlayKind::DoctorInspector);
        AppAction::RunDoctor { generation }
    }

    /// Triggers an in-place `/doctor` rerun when one is not already running.
    pub(super) fn rerun_doctor_overlay(&mut self) -> Option<AppAction> {
        if self.doctor.running {
            return None;
        }
        let generation = self.begin_doctor_run();
        self.sync_doctor_inspector();
        Some(AppAction::RunDoctor { generation })
    }

    /// Applies an async `/doctor` completion if `generation` matches the latest run.
    pub fn apply_doctor_result(&mut self, generation: u64, result: Result<DoctorReport, String>) {
        if generation != self.doctor.generation {
            return;
        }
        self.doctor.running = false;
        match result {
            Ok(report) => {
                self.doctor.report = Some(report);
                self.doctor.error = None;
            }
            Err(err) => {
                self.doctor.error = Some(DoctorError::Failed(err));
            }
        }
        self.sync_doctor_inspector();
    }

    /// Marks the active `/doctor` run as unavailable when no diagnostic runner is configured.
    pub fn apply_doctor_unavailable(&mut self, generation: u64) {
        if generation != self.doctor.generation {
            return;
        }
        self.doctor.running = false;
        self.doctor.error = Some(DoctorError::Unavailable);
        self.sync_doctor_inspector();
    }

    fn begin_doctor_run(&mut self) -> u64 {
        self.doctor.running = true;
        self.doctor.generation = self.doctor.generation.wrapping_add(1);
        self.doctor.error = None;
        self.doctor.generation
    }

    fn build_doctor_inspector_state(&self) -> InspectorState {
        let (items, banner) = self.build_doctor_inspector_items();
        InspectorState::new(
            "Doctor",
            "No diagnostic checks reported",
            items,
            doctor_inspector_global_actions(),
        )
        .with_banner(banner)
    }

    fn sync_doctor_inspector(&mut self) {
        self.sync_inspector(
            |kind| matches!(kind, OverlayKind::DoctorInspector),
            Self::build_doctor_inspector_items,
        );
    }

    fn build_doctor_inspector_items(
        &self,
    ) -> (Vec<InspectorItem>, Option<(InspectorStatus, String)>) {
        let items = self.doctor.report.as_ref().map_or_else(Vec::new, |report| {
            report
                .checks
                .iter()
                .map(|check| InspectorItem {
                    id: format!("doctor:{}", check.name),
                    depth: 0,
                    status: match check.status {
                        DoctorCheckStatus::Pass => InspectorStatus::Ok,
                        DoctorCheckStatus::Warn => InspectorStatus::Warn,
                        DoctorCheckStatus::Fail => InspectorStatus::Error,
                    },
                    name: check.name.clone(),
                    tag: None,
                    summary: check.summary.clone(),
                    details: check.details.clone(),
                    actions: Vec::new(),
                })
                .collect()
        });

        let banner = if self.doctor.running {
            Some((
                InspectorStatus::Pending,
                "Running diagnostics...".to_owned(),
            ))
        } else if let Some(err) = &self.doctor.error {
            let label = match err {
                DoctorError::Unavailable => DOCTOR_UNAVAILABLE_MESSAGE.to_owned(),
                DoctorError::Failed(reason) => format_doctor_failed(reason),
            };
            Some((InspectorStatus::Error, label))
        } else {
            self.doctor.report.as_ref().map(|report| {
                let (pass, warn, fail) = report.counts();
                let status = if fail > 0 {
                    InspectorStatus::Error
                } else if warn > 0 {
                    InspectorStatus::Warn
                } else {
                    InspectorStatus::Ok
                };
                let label = format!(
                    "{pass} passed, {warn} {}, {fail} failed",
                    crate::pluralize(warn, "warning", "warnings")
                );
                (status, label)
            })
        };

        (items, banner)
    }
}

fn doctor_inspector_global_actions() -> Vec<InspectorAction> {
    vec![
        InspectorAction {
            kind: InspectorActionKind::RerunDoctor,
            key: KeyCode::Char('R'),
            key_label: "R",
            label: "rerun",
        },
        InspectorAction {
            kind: InspectorActionKind::CopySelected,
            key: KeyCode::Char('c'),
            key_label: "c",
            label: "copy",
        },
    ]
}
