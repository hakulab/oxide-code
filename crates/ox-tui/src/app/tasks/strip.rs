use std::cell::RefCell;
use std::cmp::Ordering;
use std::mem;
use std::time::Instant;

use ox_core::agent::AgentEvent;
use ox_core::plugin::PluginTaskEvent;
use ox_core::subagent::TeamEvent;

use super::BackgroundTaskRecord;
use crate::app::{TaskId, TaskState};
use crate::render::markdown::MarkdownCache;
use crate::render::transcript_cache::TranscriptRenderCache;

pub const MAX_FINISHED_TASKS: usize = 6;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FinishedTaskCounts {
    pub completed: usize,
    pub failed: usize,
    pub cancelled: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStripItem {
    Task(usize),
    FinishedGroup {
        expanded: bool,
        counts: FinishedTaskCounts,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TaskStripSelection {
    Task(TaskId),
    FinishedToggle,
}

#[derive(Debug, Default)]
pub(in crate::app) struct BackgroundTaskStripState {
    records: Vec<BackgroundTaskRecord>,
    selected: usize,
    finished_expanded: bool,
    next_spawn_seq: u64,
    next_finished_seq: u64,
    preview_markdown_caches: RefCell<Vec<MarkdownCache>>,
    preview_render_cache: RefCell<TranscriptRenderCache>,
}

impl BackgroundTaskStripState {
    pub(in crate::app) fn records(&self) -> &[BackgroundTaskRecord] {
        &self.records
    }

    pub(super) const fn preview_markdown_caches(&self) -> &RefCell<Vec<MarkdownCache>> {
        &self.preview_markdown_caches
    }

    pub(super) const fn preview_render_cache(&self) -> &RefCell<TranscriptRenderCache> {
        &self.preview_render_cache
    }

    pub(in crate::app) fn clear_preview_caches(&self) {
        self.preview_markdown_caches.borrow_mut().clear();
        self.preview_render_cache.borrow_mut().clear();
    }

    pub(super) fn active_count(&self) -> usize {
        self.records.iter().filter(|r| r.is_active()).count()
    }

    fn finished_counts(&self) -> FinishedTaskCounts {
        let mut counts = FinishedTaskCounts::default();
        for record in &self.records {
            match record.state {
                TaskState::Completed => counts.completed += 1,
                TaskState::Failed(_) => counts.failed += 1,
                TaskState::Cancelled => counts.cancelled += 1,
                TaskState::Running(_) | TaskState::Waiting => {}
            }
        }
        counts
    }

    pub(in crate::app) fn has_running(&self) -> bool {
        self.records
            .iter()
            .any(|r| matches!(r.state, TaskState::Running(_)))
    }

    pub(super) fn strip_items(&self) -> Vec<TaskStripItem> {
        if !self.has_finished_group() {
            return (0..self.records.len()).map(TaskStripItem::Task).collect();
        }
        let active_count = self.active_count();
        let finished_count = self.records.len().saturating_sub(active_count);
        let extra = if self.finished_expanded {
            finished_count
        } else {
            0
        };
        let mut items = Vec::with_capacity(active_count + 1 + extra);
        items.extend((0..active_count).map(TaskStripItem::Task));
        items.push(TaskStripItem::FinishedGroup {
            expanded: self.finished_expanded,
            counts: self.finished_counts(),
        });
        if self.finished_expanded {
            items.extend((active_count..self.records.len()).map(TaskStripItem::Task));
        }
        items
    }

    pub(super) fn selected_strip_index(&self) -> Option<usize> {
        let len = self.strip_items().len();
        (len > 0).then(|| self.selected.min(len - 1))
    }

    pub(super) fn selected_strip_item(&self) -> Option<TaskStripItem> {
        let items = self.strip_items();
        if items.is_empty() {
            return None;
        }
        items.get(self.selected.min(items.len() - 1)).copied()
    }

    pub(super) fn selected_task_index(&self) -> Option<usize> {
        match self.selected_strip_item() {
            Some(TaskStripItem::Task(idx)) => Some(idx),
            Some(TaskStripItem::FinishedGroup { .. }) | None => None,
        }
    }

    pub(super) fn selected_record(&self) -> Option<&BackgroundTaskRecord> {
        self.selected_task_index()
            .and_then(|idx| self.records.get(idx))
    }

    pub(super) fn select_strip_at(&mut self, index: usize) -> bool {
        let len = self.strip_items().len();
        if index >= len {
            return false;
        }
        self.selected = index;
        true
    }

    pub(super) fn select_record(&mut self, record_idx: usize) -> bool {
        if record_idx >= self.records.len() {
            return false;
        }
        let items = self.strip_items();
        if let Some(strip_idx) = items
            .iter()
            .position(|item| *item == TaskStripItem::Task(record_idx))
        {
            self.selected = strip_idx;
            return true;
        }
        false
    }

    pub(super) fn select_prev(&mut self) -> bool {
        let len = self.strip_items().len();
        if len == 0 {
            self.selected = 0;
            return false;
        }
        self.selected = self.selected.min(len - 1);
        if self.selected == 0 {
            return false;
        }
        self.selected -= 1;
        true
    }

    pub(super) fn select_next(&mut self) {
        let len = self.strip_items().len();
        if len == 0 {
            self.selected = 0;
            return;
        }
        self.selected = (self.selected + 1).min(len - 1);
    }

    pub(super) fn toggle_finished_group(&mut self) -> bool {
        self.set_finished_expanded(!self.finished_expanded)
    }

    pub(in crate::app) fn set_finished_expanded(&mut self, expanded: bool) -> bool {
        if !self.has_finished_group() {
            self.finished_expanded = false;
            return false;
        }
        if self.finished_expanded == expanded {
            return false;
        }
        let prev = self.capture_selection();
        self.finished_expanded = expanded;
        self.restore_selection(prev);
        true
    }

    pub(super) const fn is_finished_expanded(&self) -> bool {
        self.finished_expanded
    }

    pub(super) fn dismiss_selected(&mut self) -> Vec<TaskId> {
        match self.selected_strip_item() {
            Some(TaskStripItem::Task(idx)) => {
                if !self.records[idx].is_finished() {
                    return Vec::new();
                }
                let removed = self.records.remove(idx).id;
                self.normalize_finished_expanded();
                self.clamp_selection();
                vec![removed]
            }
            Some(TaskStripItem::FinishedGroup { .. }) => self.dismiss_all_finished(),
            None => Vec::new(),
        }
    }

    fn dismiss_all_finished(&mut self) -> Vec<TaskId> {
        let mut removed = Vec::new();
        self.records.retain(|record| {
            if record.is_active() {
                true
            } else {
                removed.push(record.id.clone());
                false
            }
        });
        if removed.is_empty() {
            return removed;
        }
        self.finished_expanded = false;
        self.clamp_selection();
        removed
    }

    pub(super) fn apply_team_event_at(
        &mut self,
        event: TeamEvent,
        now: Instant,
    ) -> (Option<TaskId>, Vec<TaskId>) {
        match event {
            TeamEvent::Spawned(snapshot) => {
                let prev = self.capture_selection();
                let mut record = BackgroundTaskRecord::from_snapshot_at(snapshot, now);
                if record.is_finished() {
                    record.finished_seq = Some(self.take_finished_seq());
                }
                let replaced = self.upsert_record(record);
                let evicted = self.sort_records_preserving_selection(prev);
                (replaced, evicted)
            }

            TeamEvent::StateChanged {
                name,
                model,
                state,
                turns,
                session_id,
            } => {
                let prev = self.capture_selection();
                let target_id = TaskId::Subagent(name);
                let Some(idx) = self.records.iter().position(|r| r.id == target_id) else {
                    return (None, Vec::new());
                };
                self.records[idx].apply_state_change(model, state, turns, session_id, now);
                if self.records[idx].is_finished() {
                    if self.records[idx].finished_seq.is_none() {
                        self.records[idx].finished_seq = Some(self.take_finished_seq());
                    }
                } else {
                    self.records[idx].finished_seq = None;
                }
                let evicted = self.sort_records_preserving_selection(prev);
                (None, evicted)
            }

            TeamEvent::AgentEvent { name, event } => {
                self.apply_subagent_agent_event(&name, &event);
                (None, Vec::new())
            }
            TeamEvent::TurnCost { .. } => (None, Vec::new()),
        }
    }

    pub(super) fn apply_subagent_agent_event(&mut self, name: &str, event: &AgentEvent) {
        if let Some(record) = self
            .records
            .iter_mut()
            .find(|r| matches!(&r.id, TaskId::Subagent(n) if n == name))
        {
            record.apply_subagent_agent_event(event);
        }
    }

    pub(super) fn set_subagent_latest_assistant_line(&mut self, name: &str, line: Option<String>) {
        if let Some(record) = self
            .records
            .iter_mut()
            .find(|r| matches!(&r.id, TaskId::Subagent(n) if n == name))
        {
            record.set_latest_assistant_line(line);
        }
    }

    pub(super) fn apply_plugin_task_event_at(
        &mut self,
        event: PluginTaskEvent,
        now: Instant,
    ) -> (Option<TaskId>, Vec<TaskId>) {
        match event {
            PluginTaskEvent::Started {
                plugin_name,
                params,
            } => {
                let prev = self.capture_selection();
                let record = BackgroundTaskRecord::from_plugin_started_at(plugin_name, params, now);
                let replaced = self.upsert_record(record);
                let evicted = self.sort_records_preserving_selection(prev);
                (replaced, evicted)
            }

            PluginTaskEvent::Output {
                plugin_name,
                params,
            } => {
                let target_id = TaskId::Plugin {
                    plugin_name,
                    task_id: params.task_id,
                };
                if let Some(record) = self.records.iter_mut().find(|r| r.id == target_id) {
                    record.apply_plugin_output(&params.chunk);
                }
                (None, Vec::new())
            }

            PluginTaskEvent::Finished {
                plugin_name,
                params,
            } => {
                let prev = self.capture_selection();
                let target_id = TaskId::Plugin {
                    plugin_name,
                    task_id: params.task_id.clone(),
                };
                let Some(idx) = self.records.iter().position(|r| r.id == target_id) else {
                    return (None, Vec::new());
                };
                self.records[idx].apply_plugin_finished(params, now);
                if self.records[idx].finished_seq.is_none() {
                    self.records[idx].finished_seq = Some(self.take_finished_seq());
                }
                let evicted = self.sort_records_preserving_selection(prev);
                (None, evicted)
            }
        }
    }

    fn has_finished_group(&self) -> bool {
        let active_count = self.active_count();
        let finished_count = self.records.len().saturating_sub(active_count);
        finished_count > 0 && (active_count > 0 || finished_count > 1)
    }

    fn normalize_finished_expanded(&mut self) {
        if !self.has_finished_group() {
            self.finished_expanded = false;
        }
    }

    const fn take_spawn_seq(&mut self) -> u64 {
        self.next_spawn_seq = self.next_spawn_seq.saturating_add(1);
        self.next_spawn_seq
    }

    const fn take_finished_seq(&mut self) -> u64 {
        self.next_finished_seq = self.next_finished_seq.saturating_add(1);
        self.next_finished_seq
    }

    fn upsert_record(&mut self, mut record: BackgroundTaskRecord) -> Option<TaskId> {
        if let Some(existing) = self.records.iter_mut().find(|r| r.id == record.id) {
            record.spawn_seq = existing.spawn_seq;
            let replaced = mem::replace(existing, record).id;
            self.clear_preview_caches();
            Some(replaced)
        } else {
            record.spawn_seq = self.take_spawn_seq();
            self.records.push(record);
            None
        }
    }

    fn sort_records_preserving_selection(
        &mut self,
        prev: Option<TaskStripSelection>,
    ) -> Vec<TaskId> {
        self.records.sort_by(compare_task_records);
        let active_count = self.active_count();
        let max_len = active_count.saturating_add(MAX_FINISHED_TASKS);
        let evicted = if self.records.len() > max_len {
            self.records.drain(max_len..).map(|r| r.id).collect()
        } else {
            Vec::new()
        };
        self.restore_selection(prev);
        evicted
    }

    fn capture_selection(&self) -> Option<TaskStripSelection> {
        match self.selected_strip_item()? {
            TaskStripItem::Task(idx) => self
                .records
                .get(idx)
                .map(|r| TaskStripSelection::Task(r.id.clone())),
            TaskStripItem::FinishedGroup { .. } => Some(TaskStripSelection::FinishedToggle),
        }
    }

    fn restore_selection(&mut self, prev: Option<TaskStripSelection>) {
        self.normalize_finished_expanded();
        let items = self.strip_items();
        if items.is_empty() {
            self.selected = 0;
            return;
        }
        let finished_group_pos = || {
            items
                .iter()
                .position(|item| matches!(item, TaskStripItem::FinishedGroup { .. }))
        };
        match prev {
            Some(TaskStripSelection::Task(id)) => {
                if let Some(pos) = items.iter().position(
                    |item| matches!(item, TaskStripItem::Task(idx) if self.records[*idx].id == id),
                ) {
                    self.selected = pos;
                } else if self.records.iter().any(|r| r.id == id)
                    && let Some(group_pos) = finished_group_pos()
                {
                    self.selected = group_pos;
                } else {
                    self.selected = self.selected.min(items.len() - 1);
                }
            }
            Some(TaskStripSelection::FinishedToggle) => {
                if let Some(group_pos) = finished_group_pos() {
                    self.selected = group_pos;
                } else {
                    self.selected = self.selected.min(items.len() - 1);
                }
            }
            None => {
                self.selected = self.selected.min(items.len() - 1);
            }
        }
    }

    fn clamp_selection(&mut self) {
        let len = self.strip_items().len();
        if len == 0 {
            self.selected = 0;
        } else if self.selected >= len {
            self.selected = len - 1;
        }
    }
}

fn compare_task_records(a: &BackgroundTaskRecord, b: &BackgroundTaskRecord) -> Ordering {
    const fn tier(state: &TaskState) -> u8 {
        match state {
            TaskState::Running(_) => 0,
            TaskState::Waiting => 1,
            TaskState::Failed(_) | TaskState::Completed | TaskState::Cancelled => 2,
        }
    }
    let ta = tier(&a.state);
    let tb = tier(&b.state);
    ta.cmp(&tb).then_with(|| {
        if ta < 2 {
            a.spawn_seq.cmp(&b.spawn_seq)
        } else {
            b.finished_seq
                .unwrap_or(0)
                .cmp(&a.finished_seq.unwrap_or(0))
                .then_with(|| b.spawn_seq.cmp(&a.spawn_seq))
        }
    })
}
