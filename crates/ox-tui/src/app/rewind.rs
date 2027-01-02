//! Fullscreen `/rewind` picker state, key handling, and restore overlays.

use std::cell::Cell;
use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::session::{ConflictPolicy, FileRestorePlan, RestoreConflict, RestoreOp};

use super::events::is_rewindable_user_turn;
use super::{
    App, AppAction, BUSY_COMMAND_NOTICE_KEY, ExpandState, FullscreenMode, OverlayKind, RewindMode,
    RewindState, with_session_store,
};
use crate::hints::HINT_ID_TOOL_ERROR;
use crate::input::dismiss::DismissPolicy;
use crate::input::overlay::Overlay;
use crate::notices::NoticeSeverity;

const MAX_OVERLAY_DETAIL_LINES: usize = 6;

const REWIND_MODE_OPTIONS: [(RewindMode, &str); 3] = [
    (RewindMode::ChatAndFiles, "Rewind chat + restore files"),
    (RewindMode::ChatOnly, "Rewind chat only"),
    (RewindMode::FilesOnly, "Restore files only"),
];

const REWIND_CONFLICT_POLICIES: [ConflictPolicy; 2] = [
    ConflictPolicy::SkipConflicting,
    ConflictPolicy::OverwriteConflicting,
];

impl RewindState {
    const fn new(
        turn_count: usize,
        prefill: bool,
        expand: ExpandState,
        per_turn_file_counts: Vec<usize>,
        cumulative_file_counts: Vec<usize>,
    ) -> Self {
        Self {
            selected_turn: turn_count.saturating_sub(1),
            turn_count,
            prefill,
            expand,
            per_turn_file_counts,
            cumulative_file_counts,
            scroll: Cell::new(0),
            needs_scroll_to_selected: Cell::new(true),
        }
    }

    #[must_use]
    pub(crate) fn per_turn_file_counts(&self) -> &[usize] {
        &self.per_turn_file_counts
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
        if self.guard_read_only_command() {
            return;
        }
        if self.is_busy() {
            self.push_notice(
                BUSY_COMMAND_NOTICE_KEY,
                NoticeSeverity::Warn,
                "Cannot rewind while the agent is busy.",
            );
            return;
        }
        let has_summary = self
            .active_session()
            .transcript
            .has_leading_compaction_summary;
        let turn_count = self
            .active_session()
            .transcript
            .messages
            .iter()
            .enumerate()
            .filter(|&(idx, message)| is_rewindable_user_turn(idx, message, has_summary))
            .count();
        if turn_count == 0 {
            self.push_system_message("No user turns to rewind to.");
            return;
        }

        let (mut per_turn_file_counts, mut cumulative_file_counts) = if self.daemon_mode {
            (Vec::new(), Vec::new())
        } else {
            match (
                self.session_store().cloned(),
                self.active_session().meta.session_id.as_deref(),
            ) {
                (Some(store), Some(session_id)) => {
                    match with_session_store(&store, |s| {
                        s.active_turn_file_change_counts(session_id)
                    }) {
                        Ok(counts) => {
                            let mut per_turn = counts.per_turn;
                            let mut cumulative = counts.cumulative_from;
                            if counts.unlinked_count > 0 && per_turn.len() < turn_count {
                                while per_turn.len() + 1 < turn_count {
                                    per_turn.push(0);
                                    cumulative.push(counts.unlinked_count);
                                }
                                per_turn.push(counts.unlinked_count);
                                cumulative.push(counts.unlinked_count);
                            }
                            (per_turn, cumulative)
                        }
                        Err(_) => (Vec::new(), Vec::new()),
                    }
                }
                _ => (Vec::new(), Vec::new()),
            }
        };
        per_turn_file_counts.truncate(turn_count);
        cumulative_file_counts.truncate(turn_count);

        self.mark_hint_feature_used(HINT_ID_TOOL_ERROR);
        self.clear_overlay();
        self.last_click = None;
        self.active_session_mut().composer.clear_trigger();
        let expand = self.active_session().transcript.expand.clone();
        self.set_fullscreen(FullscreenMode::Rewind(RewindState::new(
            turn_count,
            prefill,
            expand,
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
        let items: Vec<String> = REWIND_MODE_OPTIONS
            .iter()
            .map(|(_, label)| (*label).to_owned())
            .collect();
        let cwd = self.active_session().meta.cwd.as_deref().map(Path::new);
        let details = format_rewind_plan_details(&plan, cwd);
        let file_count = plan.entries.len();
        let file_word = crate::pluralize(file_count, "file", "files");
        let title = format!("Rewind ({file_count} {file_word} modified)");
        self.open_overlay_with_kind(
            Overlay::select(title, items)
                .with_details(details)
                .non_filterable(),
            OverlayKind::RewindModeSelect {
                turn_index,
                prefill,
                plan,
            },
        );
    }

    pub(super) fn complete_rewind_mode_overlay(
        &mut self,
        turn_index: usize,
        prefill: bool,
        plan: &FileRestorePlan,
        index: usize,
    ) -> Option<AppAction> {
        let (mode, _) = REWIND_MODE_OPTIONS.get(index).copied()?;
        if mode != RewindMode::ChatOnly && plan.has_conflicts() {
            self.open_rewind_conflict_overlay(turn_index, prefill, mode, plan);
            None
        } else {
            Some(AppAction::ExecuteRewind {
                turn_index,
                prefill,
                mode,
                conflict_policy: ConflictPolicy::SkipConflicting,
            })
        }
    }

    pub(super) fn open_rewind_conflict_overlay(
        &mut self,
        turn_index: usize,
        prefill: bool,
        mode: RewindMode,
        plan: &FileRestorePlan,
    ) {
        let conflict_count = plan.conflict_count();
        let non_conflicting = plan.entries.len().saturating_sub(conflict_count);
        let skip_label = if non_conflicting > 0 {
            let other_word = crate::pluralize(non_conflicting, "file", "files");
            format!("Skip conflicting files (restore {non_conflicting} other {other_word})")
        } else {
            "Skip all conflicting files (no files will be restored)".to_owned()
        };
        let items = vec![
            skip_label,
            "Force-restore conflicting files (overwrite or delete)".to_owned(),
        ];
        let cwd = self.active_session().meta.cwd.as_deref().map(Path::new);
        let details = format_rewind_conflict_details(plan, cwd);
        let file_word = crate::pluralize(conflict_count, "file", "files");
        let title = format!("External edits detected ({conflict_count} {file_word})");
        self.open_overlay_with_kind(
            Overlay::select(title, items)
                .with_details(details)
                .non_filterable(),
            OverlayKind::RewindConflictConfirm {
                turn_index,
                prefill,
                mode,
            },
        );
    }

    pub(super) fn complete_rewind_conflict_overlay(
        turn_index: usize,
        prefill: bool,
        mode: RewindMode,
        index: usize,
    ) -> Option<AppAction> {
        let conflict_policy = REWIND_CONFLICT_POLICIES.get(index).copied()?;
        Some(AppAction::ExecuteRewind {
            turn_index,
            prefill,
            mode,
            conflict_policy,
        })
    }

    pub(super) fn handle_rewind_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        if DismissPolicy::EscOrQ.matches(key) {
            self.cancel_rewind();
            return None;
        }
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

            _ => None,
        }
    }

    pub(super) fn confirm_rewind(&mut self) -> Option<AppAction> {
        let Some(FullscreenMode::Rewind(state)) = self.take_fullscreen() else {
            return None;
        };
        self.last_click = None;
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
        let has_summary = self
            .active_session()
            .transcript
            .has_leading_compaction_summary;
        let prefill = if state.prefill {
            self.active_session()
                .transcript
                .messages
                .iter()
                .enumerate()
                .filter(|&(idx, message)| is_rewindable_user_turn(idx, message, has_summary))
                .nth(state.selected_turn)
                .map(|(_, msg)| msg.display_content().to_vec())
        } else {
            None
        };
        Some(AppAction::Fork {
            turn_index: Some(state.selected_turn),
            prefill,
        })
    }

    pub(super) fn cancel_rewind(&mut self) {
        if matches!(self.fullscreen, Some(FullscreenMode::Rewind(_))) {
            _ = self.take_fullscreen();
            self.last_click = None;
        }
    }
}

fn format_rewind_plan_details(plan: &FileRestorePlan, cwd: Option<&Path>) -> Vec<String> {
    let bash_line = format_bash_warning_line(&plan.bash_commands);
    let reserved = usize::from(bash_line.is_some());
    let file_budget = MAX_OVERLAY_DETAIL_LINES.saturating_sub(reserved);

    let total = plan.entries.len();
    let shown = if total <= file_budget {
        total
    } else {
        file_budget.saturating_sub(1)
    };

    let mut details = Vec::with_capacity(MAX_OVERLAY_DETAIL_LINES);
    for entry in plan.entries.iter().take(shown) {
        let display_path = display_relative_path(&entry.path, cwd);
        let op_label = match entry.op {
            RestoreOp::RestoreContent { .. } => "restore",
            RestoreOp::DeleteCreated => "delete",
            RestoreOp::SkipOversized { .. } => "oversized (>10 MiB, skipped)",
        };
        let mut line = format!("  {op_label}: {display_path}");
        if entry.conflict.is_some() {
            line.push_str(" [conflict]");
        }
        details.push(line);
    }

    let remaining = total.saturating_sub(shown);
    if remaining > 0 {
        let file_word = crate::pluralize(remaining, "file", "files");
        details.push(format!("  ... and {remaining} more {file_word}"));
    }
    if let Some(note) = bash_line {
        details.push(note);
    }
    details
}

fn format_bash_warning_line(bash_commands: &[String]) -> Option<String> {
    let first = bash_commands.first()?;
    let single_line = first.lines().next().unwrap_or(first).trim();
    let count = bash_commands.len();
    if count == 1 {
        Some(format!(
            "Note: 1 bash command will not be undone: $ {single_line}"
        ))
    } else {
        Some(format!(
            "Note: {count} bash commands will not be undone (first: $ {single_line})"
        ))
    }
}

fn format_rewind_conflict_details(plan: &FileRestorePlan, cwd: Option<&Path>) -> Vec<String> {
    let conflicting: Vec<_> = plan
        .entries
        .iter()
        .filter(|entry| entry.conflict.is_some())
        .collect();
    let total = conflicting.len();
    let shown = if total <= MAX_OVERLAY_DETAIL_LINES {
        total
    } else {
        MAX_OVERLAY_DETAIL_LINES.saturating_sub(1)
    };

    let mut details = Vec::with_capacity(MAX_OVERLAY_DETAIL_LINES);
    for entry in conflicting.iter().take(shown) {
        let display_path = display_relative_path(&entry.path, cwd);
        let reason = match entry.conflict {
            Some(RestoreConflict::ModifiedExternally { .. }) => "modified externally",
            Some(RestoreConflict::DeletedExternally) => "deleted externally",
            Some(RestoreConflict::NotRegularFile) => "replaced by non-regular file",
            None => continue,
        };
        let action_note = match entry.op {
            RestoreOp::RestoreContent { .. } => "will overwrite",
            RestoreOp::DeleteCreated => "will delete",
            RestoreOp::SkipOversized { .. } => "oversized, skipped",
        };
        details.push(format!("  {display_path} ({reason}, {action_note})"));
    }

    let remaining = total.saturating_sub(shown);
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

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use ox_core::message::{ContentBlock, Message, Role};
    use ox_core::plugin::FileChangeSnapshot;
    use ox_core::session::SessionStore;
    use ox_core::test_support::TEST_MODEL;

    use super::*;

    #[test]
    fn open_rewind_picker_hides_local_file_change_counts_in_daemon_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(Mutex::new(SessionStore::open_in_memory().expect("store")));
        let file_path = dir.path().join("changed.txt");
        std::fs::write(&file_path, "before").expect("write file");
        let msgs = vec![
            Message::user("edit file"),
            Message::new(
                Role::Assistant,
                vec![ContentBlock::ToolCall {
                    id: "tc-1".into(),
                    name: "write".into(),
                    arguments: serde_json::json!({ "path": "changed.txt" }),
                    thought_signature: None,
                    wire: None,
                }],
            ),
            Message::assistant("done"),
        ];
        {
            let guard = store.lock().expect("lock store");
            guard
                .create_session("s-daemon", "daemon", TEST_MODEL, "/home/u/src/app")
                .expect("create session");
            _ = guard
                .record_file_snapshots(
                    "s-daemon",
                    "tc-1",
                    &[FileChangeSnapshot {
                        path: file_path.clone(),
                        existed: false,
                        staged_pre_path: None,
                        pre_size_bytes: None,
                        pre_mode: None,
                        oversized: false,
                        post_sha256: "abc".into(),
                    }],
                )
                .expect("record snapshot");
            for msg in &msgs {
                _ = guard
                    .append_message("s-daemon", msg)
                    .expect("append message");
            }
        }

        let mut app = App::new(TEST_MODEL)
            .with_daemon_mode(true)
            .with_session_store(store)
            .with_session_id("s-daemon");
        app.replace_transcript_from_messages(msgs);

        app.open_rewind_picker(false);

        let Some(FullscreenMode::Rewind(rewind)) = app.fullscreen() else {
            panic!("expected rewind fullscreen mode");
        };
        assert_eq!(rewind.per_turn_file_counts(), &[0usize; 0]);
        assert_eq!(rewind.cumulative_files_for_selected(), 0);
    }
}
