//! `/doctor` diagnostic report projection into [`InspectorState`].

use crossterm::event::KeyCode;

use super::{ActiveOverlay, App, AppAction, OverlayKind};
use crate::doctor::{DoctorCheckStatus, DoctorReport};
use crate::input::inspector::{InspectorAction, InspectorItem, InspectorState, InspectorStatus};
use crate::input::overlay::Overlay;

/// Cached state for the in-TUI `/doctor` inspector overlay.
#[derive(Debug, Default)]
pub(super) struct DoctorInspectorState {
    pub(super) running: bool,
    pub(super) generation: u64,
    pub(super) report: Option<DoctorReport>,
    pub(super) error: Option<String>,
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
                self.doctor.error = Some(err);
            }
        }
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
        let is_doctor_inspector = matches!(
            self.overlay.as_ref(),
            Some(ActiveOverlay {
                overlay: Overlay::Inspector(_),
                kind: OverlayKind::DoctorInspector,
            })
        );
        if !is_doctor_inspector {
            return;
        }
        let (items, banner) = self.build_doctor_inspector_items();
        if let Some(ActiveOverlay {
            overlay: Overlay::Inspector(state),
            kind: OverlayKind::DoctorInspector,
        }) = self.overlay.as_mut()
        {
            state.update_items(items, banner);
        }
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
        } else if let Some(err) = self.doctor.error.as_deref() {
            Some((InspectorStatus::Error, format!("Diagnostics failed: {err}")))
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
            id: "rerun",
            key: KeyCode::Char('R'),
            key_label: "R",
            label: "rerun",
            requires_idle: false,
        },
        InspectorAction {
            id: "copy",
            key: KeyCode::Char('c'),
            key_label: "c",
            label: "copy",
            requires_idle: false,
        },
    ]
}
