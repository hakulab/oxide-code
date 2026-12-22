//! Fullscreen `/rewind` picker state and key handling.

use std::cell::Cell;
use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::session::{FileRestorePlan, RestoreConflict, RestoreOp};

use super::events::is_rewindable_user_turn;
use super::{
    App, AppAction, BUSY_COMMAND_NOTICE_KEY, FullscreenMode, OverlayKind, RewindMode, RewindState,
    message_text, with_session_store,
};
use crate::input::overlay::Overlay;
use crate::notices::NoticeSeverity;

const MAX_OVERLAY_DETAIL_FILES: usize = 12;
const MAX_OVERLAY_BASH_NOTES: usize = 5;

impl RewindState {
    const fn new(
        turn_count: usize,
        prefill: bool,
        saved_expanded: bool,
        per_turn_file_counts: Vec<usize>,
        cumulative_file_counts: Vec<usize>,
    ) -> Self {
        Self {
            selected_turn: turn_count.saturating_sub(1),
            turn_count,
            prefill,
            saved_expanded,
            per_turn_file_counts,
            cumulative_file_counts,
            scroll: Cell::new(0),
            needs_scroll_to_selected: Cell::new(true),
        }
    }

    #[must_use]
    pub fn files_for_turn(&self, turn_idx: usize) -> usize {
        self.per_turn_file_counts
            .get(turn_idx)
            .copied()
            .unwrap_or(0)
    }

    #[must_use]
    pub fn cumulative_files_for_selected(&self) -> usize {
        self.cumulative_file_counts
            .get(self.selected_turn)
            .copied()
            .unwrap_or(0)
    }

    fn select_prev(&mut self) {
        self.selected_turn = self.selected_turn.saturating_sub(1);
        self.needs_scroll_to_selected.set(true);
    }

    fn select_next(&mut self) {
        let max_turn = self.turn_count.saturating_sub(1);
        self.selected_turn = (self.selected_turn + 1).min(max_turn);
        self.needs_scroll_to_selected.set(true);
    }

    pub(super) fn select_turn(&mut self, idx: usize) -> bool {
        if idx >= self.turn_count {
            return false;
        }
        self.selected_turn = idx;
        self.needs_scroll_to_selected.set(false);
        true
    }

    pub(super) fn scroll_by(&self, lines: u16, up: bool) {
        let next = if up {
            self.scroll.get().saturating_add(lines)
        } else {
            self.scroll.get().saturating_sub(lines)
        };
        self.scroll.set(next);
        self.needs_scroll_to_selected.set(false);
    }
}

impl App {
    pub(super) fn open_rewind_picker(&mut self, prefill: bool) {
        if self.is_busy() {
            self.push_notice(
                BUSY_COMMAND_NOTICE_KEY,
                NoticeSeverity::Warn,
                "Cannot rewind while the agent is busy.",
            );
            return;
        }
        let has_summary = self.transcript.has_leading_compaction_summary;
        let turn_count = self
            .transcript
            .messages
            .iter()
            .enumerate()
            .filter(|&(idx, message)| is_rewindable_user_turn(idx, message, has_summary))
            .count();
        if turn_count == 0 {
            self.push_system_message("no user turns to rewind to");
            return;
        }
        let (per_turn_file_counts, cumulative_file_counts) = match (
            self.session_store().cloned(),
            self.session.session_id.as_deref(),
        ) {
            (Some(store), Some(session_id)) => {
                match with_session_store(&store, |s| s.active_turn_file_change_counts(session_id)) {
                    Ok(counts) => (counts.per_turn, counts.cumulative_from),
                    Err(_) => (Vec::new(), Vec::new()),
                }
            }
            _ => (Vec::new(), Vec::new()),
        };

        self.clear_overlay();
        self.last_click = None;
        self.composer.clear_trigger();
        self.set_fullscreen(FullscreenMode::Rewind(RewindState::new(
            turn_count,
            prefill,
            self.transcript.expanded,
            per_turn_file_counts,
            cumulative_file_counts,
        )));
    }

    pub fn open_rewind_mode_overlay(
        &mut self,
        turn_index: usize,
        prefill: bool,
        plan: FileRestorePlan,
    ) {
        let items = vec![
            "Rewind chat + restore files".to_owned(),
            "Rewind chat only".to_owned(),
            "Restore files only".to_owned(),
        ];
        let cwd = self.session.cwd.as_deref().map(Path::new);
        let details = format_rewind_plan_details(&plan, cwd);
        let file_count = plan.entries.len();
        let file_word = crate::pluralize(file_count, "file", "files");
        let title = format!("Rewind ({file_count} {file_word} modified)");
        self.open_overlay_with_kind(
            Overlay::select_with_details(title, items, 0, details),
            OverlayKind::RewindModeSelect {
                turn_index,
                prefill,
                plan,
            },
        );
    }

    pub(super) fn open_rewind_conflict_overlay(
        &mut self,
        turn_index: usize,
        prefill: bool,
        mode: RewindMode,
        plan: &FileRestorePlan,
    ) {
        let items = vec![
            "Skip conflicting files (restore non-conflicting only)".to_owned(),
            "Force-overwrite conflicting files".to_owned(),
        ];
        let cwd = self.session.cwd.as_deref().map(Path::new);
        let details = format_rewind_conflict_details(plan, cwd);
        let conflict_count = plan.conflict_count();
        let file_word = crate::pluralize(conflict_count, "file", "files");
        let title = format!("External edits detected ({conflict_count} {file_word})");
        self.open_overlay_with_kind(
            Overlay::select_with_details(title, items, 0, details),
            OverlayKind::RewindConflictConfirm {
                turn_index,
                prefill,
                mode,
            },
        );
    }

    pub(super) fn handle_rewind_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        if let Some(command) = self.keymap.resolve(&key)
            && self.execute_transcript_viewport_command(command)
        {
            return None;
        }

        match (key.code, key.modifiers) {
            (KeyCode::Up | KeyCode::Char('k'), KeyModifiers::NONE) | (KeyCode::BackTab, _) => {
                if let Some(FullscreenMode::Rewind(state)) = &mut self.fullscreen {
                    state.select_prev();
                }
                None
            }

            (KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab, KeyModifiers::NONE) => {
                if let Some(FullscreenMode::Rewind(state)) = &mut self.fullscreen {
                    state.select_next();
                }
                None
            }

            (KeyCode::Enter, KeyModifiers::NONE) => self.confirm_rewind(),

            (KeyCode::Char('f'), KeyModifiers::NONE) => self.fork_rewind(),

            (KeyCode::Esc, KeyModifiers::NONE) => {
                self.cancel_rewind();
                None
            }

            _ => None,
        }
    }

    pub(super) fn confirm_rewind(&mut self) -> Option<AppAction> {
        let Some(FullscreenMode::Rewind(state)) = self.take_fullscreen() else {
            return None;
        };
        self.last_click = None;
        self.transcript.expanded = state.saved_expanded;
        Some(AppAction::Rewind {
            turn_index: state.selected_turn,
            prefill: state.prefill,
        })
    }

    pub(super) fn fork_rewind(&mut self) -> Option<AppAction> {
        let Some(FullscreenMode::Rewind(state)) = self.take_fullscreen() else {
            return None;
        };
        self.last_click = None;
        self.transcript.expanded = state.saved_expanded;
        let has_summary = self.transcript.has_leading_compaction_summary;
        let prefill = if state.prefill {
            self.transcript
                .messages
                .iter()
                .enumerate()
                .filter(|&(idx, message)| is_rewindable_user_turn(idx, message, has_summary))
                .nth(state.selected_turn)
                .map(|(_, msg)| message_text(msg))
        } else {
            None
        };
        Some(AppAction::Fork {
            turn_index: Some(state.selected_turn),
            prefill,
        })
    }

    pub(super) fn cancel_rewind(&mut self) {
        if let Some(FullscreenMode::Rewind(state)) = self.take_fullscreen() {
            self.last_click = None;
            self.transcript.expanded = state.saved_expanded;
        }
    }
}

fn format_rewind_plan_details(plan: &FileRestorePlan, cwd: Option<&Path>) -> Vec<String> {
    let mut details = Vec::new();
    for entry in plan.entries.iter().take(MAX_OVERLAY_DETAIL_FILES) {
        let display_path = display_relative_path(&entry.path, cwd);
        let op_label = match entry.op {
            RestoreOp::RestoreContent { .. } => "restore",
            RestoreOp::DeleteCreated => "delete",
            RestoreOp::SkipOversized { .. } => "oversized (skipped)",
        };
        let conflict_tag = if entry.conflict.is_some() {
            " [conflict]"
        } else {
            ""
        };
        details.push(format!("  {op_label}: {display_path}{conflict_tag}"));
    }
    let remaining = plan.entries.len().saturating_sub(MAX_OVERLAY_DETAIL_FILES);
    if remaining > 0 {
        let file_word = crate::pluralize(remaining, "file", "files");
        details.push(format!("  ... and {remaining} more {file_word}"));
    }
    if !plan.bash_commands.is_empty() {
        let count = plan.bash_commands.len();
        let cmd_word = crate::pluralize(count, "command", "commands");
        details.push(format!(
            "Note: {count} bash {cmd_word} in these turns will not be undone:"
        ));
        for cmd in plan.bash_commands.iter().take(MAX_OVERLAY_BASH_NOTES) {
            let single_line = cmd.lines().next().unwrap_or(cmd).trim();
            details.push(format!("  $ {single_line}"));
        }
        let more_cmds = plan
            .bash_commands
            .len()
            .saturating_sub(MAX_OVERLAY_BASH_NOTES);
        if more_cmds > 0 {
            details.push(format!("  ... and {more_cmds} more"));
        }
    }
    details
}

fn format_rewind_conflict_details(plan: &FileRestorePlan, cwd: Option<&Path>) -> Vec<String> {
    let mut details = Vec::new();
    let conflicting: Vec<_> = plan
        .entries
        .iter()
        .filter(|entry| entry.conflict.is_some())
        .collect();
    for entry in conflicting.iter().take(MAX_OVERLAY_DETAIL_FILES) {
        let display_path = display_relative_path(&entry.path, cwd);
        let reason = match entry.conflict {
            Some(RestoreConflict::ModifiedExternally { .. }) => "modified externally",
            Some(RestoreConflict::DeletedExternally) => "deleted externally",
            None => continue,
        };
        details.push(format!("  {display_path} ({reason})"));
    }
    let remaining = conflicting.len().saturating_sub(MAX_OVERLAY_DETAIL_FILES);
    if remaining > 0 {
        let file_word = crate::pluralize(remaining, "file", "files");
        details.push(format!("  ... and {remaining} more {file_word}"));
    }
    details
}

fn display_relative_path(path: &Path, cwd: Option<&Path>) -> String {
    if let Some(root) = cwd
        && let Ok(rel) = path.strip_prefix(root)
    {
        return rel.display().to_string();
    }
    path.display().to_string()
}
