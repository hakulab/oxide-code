//! Fullscreen background task preview state, navigation, and key handling.

use std::cell::RefCell;
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::BackgroundTaskRecord;
use crate::app::{
    App, AppAction, CodeBlockSurface, ExpandState, FullscreenMode, LocalNotice, ScrollState,
    TaskId, TaskPreviewState,
};
use crate::hints::HINT_ID_COLLAPSED_TOOLS;
use crate::input::dismiss::DismissPolicy;
use crate::input::keymap::CommandId;
use crate::notices::{Notice, NoticeSeverity};
use crate::render::markdown::MarkdownCache;
use crate::render::transcript_cache::TranscriptRenderCache;

const TASK_CANCEL_ERROR_NOTICE_KEY: &str = "task.cancel.error";
const TASK_CANCEL_ERROR_TTL: Duration = Duration::from_secs(5);

impl TaskPreviewState {
    #[must_use]
    pub fn new(task_id: TaskId, expanded: bool) -> Self {
        Self {
            task_id,
            scroll: ScrollState::new(),
            expand: ExpandState::new(expanded),
            notice: None,
        }
    }

    fn reset_for(&mut self, task_id: &TaskId, expanded: bool) {
        self.task_id.clone_from(task_id);
        self.expand.set_default(expanded);
        self.scroll.reset();
        self.notice = None;
    }

    pub fn scroll_by(&self, lines: u16, up: bool) {
        self.scroll.scroll_by(lines, up);
    }

    #[must_use]
    pub fn page_scroll_step(&self) -> u16 {
        self.scroll.page_scroll_step()
    }
}

impl App {
    pub(crate) const fn task_preview_markdown_caches(&self) -> &RefCell<Vec<MarkdownCache>> {
        self.tasks.preview_markdown_caches()
    }

    pub(crate) const fn task_preview_render_cache(&self) -> &RefCell<TranscriptRenderCache> {
        self.tasks.preview_render_cache()
    }

    #[must_use]
    pub fn task_preview_record(
        &self,
        state: &TaskPreviewState,
    ) -> Option<(usize, &BackgroundTaskRecord)> {
        self.tasks
            .records()
            .iter()
            .enumerate()
            .find(|(_, record)| record.id == state.task_id)
    }

    pub fn open_task_preview(&mut self, index: usize) -> bool {
        let Some(id) = self
            .tasks
            .records()
            .get(index)
            .filter(|r| !r.is_subagent())
            .map(|r| r.id.clone())
        else {
            return false;
        };
        _ = self.tasks.select_record(index);
        self.unfocus_task_strip();
        self.clear_task_preview_caches();
        let expanded = true;
        self.set_fullscreen(FullscreenMode::TaskPreview(TaskPreviewState::new(
            id, expanded,
        )));
        self.last_click = None;
        true
    }

    pub fn open_task_preview_selected(&mut self) -> bool {
        let Some(idx) = self.tasks.selected_task_index() else {
            return false;
        };
        self.open_task_preview(idx)
    }

    pub fn close_task_preview(&mut self) {
        if matches!(self.fullscreen, Some(FullscreenMode::TaskPreview(_))) {
            _ = self.take_fullscreen();
            self.last_click = None;
            self.clear_task_preview_caches();
        }
    }

    pub fn set_task_preview_notice(&mut self, severity: NoticeSeverity, notice: impl Into<String>) {
        if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() {
            state.notice = Some(LocalNotice::new(severity, notice));
        }
    }

    /// Shows in the `TaskPreview` footer when open, or as a transient notice otherwise.
    pub fn report_task_cancel_error(&mut self, message: impl Into<String>) {
        let message = message.into();
        if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() {
            state.notice = Some(LocalNotice::new(NoticeSeverity::Error, message));
        } else {
            self.upsert_notice(
                Notice::new(TASK_CANCEL_ERROR_NOTICE_KEY, NoticeSeverity::Error, message)
                    .with_default_action_hint()
                    .queued_for(TASK_CANCEL_ERROR_TTL),
            );
        }
    }

    pub(in crate::app) fn switch_task_preview(&mut self, delta: isize) {
        let plugin_indices: Vec<usize> = self
            .tasks
            .records()
            .iter()
            .enumerate()
            .filter_map(|(idx, r)| (!r.is_subagent()).then_some(idx))
            .collect();
        let len = plugin_indices.len();
        if len == 0 {
            self.close_task_preview();
            return;
        }
        let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() else {
            return;
        };
        let records = self.tasks.records();
        let current = plugin_indices
            .iter()
            .position(|&idx| records[idx].id == state.task_id)
            .unwrap_or(0);
        let next_pos = if delta < 0 {
            if current == 0 { len - 1 } else { current - 1 }
        } else {
            (current + 1) % len
        };
        if next_pos != current {
            let next_idx = plugin_indices[next_pos];
            self.reset_task_preview_to_index(next_idx);
            _ = self.tasks.select_record(next_idx);
            self.unfocus_task_strip();
        }
    }

    pub(in crate::app) fn sync_task_preview_target(&mut self, replaced_task_id: Option<&TaskId>) {
        let Some(task_id) = self
            .task_preview_state_mut()
            .map(|state| state.task_id.clone())
        else {
            return;
        };
        if let Some((idx, record)) = self
            .tasks
            .records()
            .iter()
            .enumerate()
            .find(|(_, r)| r.id == task_id && !r.is_subagent())
        {
            if replaced_task_id == Some(&task_id) {
                self.reset_task_preview_to_index(idx);
            } else {
                let evicted = record.evicted_entries();
                if let Some(state) = self.task_preview_state_mut() {
                    state.expand.prune_before(evicted);
                }
            }
            return;
        }
        let fallback_idx = self
            .tasks
            .selected_task_index()
            .filter(|&idx| {
                self.tasks
                    .records()
                    .get(idx)
                    .is_some_and(|r| !r.is_subagent())
            })
            .or_else(|| self.tasks.records().iter().position(|r| !r.is_subagent()));
        if let Some(fallback_idx) = fallback_idx {
            self.reset_task_preview_to_index(fallback_idx);
        } else if let Some(FullscreenMode::EntryViewer(ev)) = self.fullscreen.as_mut() {
            ev.return_to = None;
            self.clear_task_preview_caches();
        } else {
            self.close_task_preview();
        }
    }

    fn reset_task_preview_to_index(&mut self, index: usize) {
        let Some(id) = self
            .tasks
            .records()
            .get(index)
            .filter(|r| !r.is_subagent())
            .map(|record| record.id.clone())
        else {
            self.close_task_preview();
            return;
        };
        if let Some(state) = self.task_preview_state_mut() {
            state.reset_for(&id, true);
        }
        self.clear_task_preview_caches();
    }

    fn task_preview_state_mut(&mut self) -> Option<&mut TaskPreviewState> {
        match self.fullscreen.as_mut() {
            Some(FullscreenMode::TaskPreview(state)) => Some(state),
            Some(FullscreenMode::EntryViewer(ev)) => match ev.return_to.as_deref_mut() {
                Some(FullscreenMode::TaskPreview(state)) => Some(state),
                _ => None,
            },
            _ => None,
        }
    }

    fn clear_task_preview_caches(&mut self) {
        self.tasks.clear_preview_caches();
        self.clear_copied_code_block_for(CodeBlockSurface::TaskPreview);
    }

    pub(in crate::app) fn handle_task_preview_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        if self.tasks.records().is_empty() {
            self.close_task_preview();
            return None;
        }

        if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() {
            state.notice = None;
        }

        if self.keymap.resolve(&key) == Some(CommandId::ToggleExpand) {
            if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() {
                state.expand.toggle_all();
                self.mark_hint_feature_used(HINT_ID_COLLAPSED_TOOLS);
            }
            return None;
        }

        if DismissPolicy::EscOrQ.matches(key) {
            self.close_task_preview();
            return None;
        }

        if !matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT) {
            return None;
        }

        match key.code {
            KeyCode::Left => {
                self.switch_task_preview(-1);
                None
            }
            KeyCode::Right => {
                self.switch_task_preview(1);
                None
            }
            KeyCode::Up => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll_by(1, true);
                }
                None
            }
            KeyCode::Down => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll_by(1, false);
                }
                None
            }
            KeyCode::PageUp => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll_by(state.page_scroll_step(), true);
                }
                None
            }
            KeyCode::PageDown => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll_by(state.page_scroll_step(), false);
                }
                None
            }
            KeyCode::Home => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll.set_offset(u16::MAX);
                }
                None
            }
            KeyCode::End => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll.reset();
                }
                None
            }
            KeyCode::Char('k') => self.cancel_previewed_task(),
            _ => None,
        }
    }

    pub(in crate::app) fn cancel_previewed_task(&self) -> Option<AppAction> {
        let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() else {
            return None;
        };
        let (_, record) = self.task_preview_record(state)?;
        record
            .is_active()
            .then(|| AppAction::CancelTask(record.id.clone()))
    }
}
