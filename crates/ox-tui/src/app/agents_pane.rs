//! Unified `Agents` sidebar pane state, row projection, and key and mouse interactions for
//! [`App`].

use std::cell::Cell;
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::dispatch::is_help_shortcut;
use super::dock::{DockSlot, PaneKind};
use super::{
    App, AppAction, BackgroundTaskRecord, FinishedTaskCounts, FocusTarget, NormalFocus,
    SessionTarget, SessionViewState, TaskId, TaskState, TopScrollState,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentsRowKind {
    Root,
    Attached(String),
    Subagent(String),
    PluginTask {
        plugin_name: String,
        task_id: String,
    },
    FinishedGroup {
        expanded: bool,
        counts: FinishedTaskCounts,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentsRowStatus {
    Idle,
    Running,
    Waiting,
    Completed,
    Failed,
    Cancelled,
}

impl AgentsRowStatus {
    #[must_use]
    pub const fn is_finished(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentsRow {
    pub kind: AgentsRowKind,
    pub label: String,
    pub status: AgentsRowStatus,
    pub is_focused_session: bool,
    pub has_unread: bool,
    pub has_pending_permission: bool,
    pub elapsed: Option<Duration>,
    pub detail: Option<String>,
    /// Index into `app.background_tasks()` when backed by a background task record.
    pub task_record_index: Option<usize>,
}

#[derive(Debug, Default)]
pub struct AgentsPaneState {
    pub selected: usize,
    pub finished_expanded: bool,
    pub scroll: TopScrollState,
    pub(crate) needs_scroll_to_selected: Cell<bool>,
}

impl AgentsPaneState {
    pub fn clamp_selection(&mut self, row_count: usize) {
        if row_count == 0 {
            self.selected = 0;
        } else if self.selected >= row_count {
            self.selected = row_count - 1;
        }
    }

    pub fn select_prev(&mut self, row_count: usize) {
        if row_count == 0 {
            self.selected = 0;
            return;
        }
        self.clamp_selection(row_count);
        self.selected = self.selected.saturating_sub(1);
        self.needs_scroll_to_selected.set(true);
    }

    pub fn select_next(&mut self, row_count: usize) {
        if row_count == 0 {
            self.selected = 0;
            return;
        }
        self.selected = (self.selected + 1).min(row_count - 1);
        self.needs_scroll_to_selected.set(true);
    }

    pub const fn toggle_finished(&mut self) {
        self.finished_expanded = !self.finished_expanded;
    }
}

impl App {
    #[must_use]
    pub const fn agents_pane(&self) -> &AgentsPaneState {
        &self.agents_pane
    }

    #[must_use]
    pub fn is_agents_pane_open(&self) -> bool {
        self.dock.is_pane_active(PaneKind::Agents)
    }

    #[must_use]
    pub fn is_agents_pane_focused(&self) -> bool {
        matches!(self.focus_target(), FocusTarget::Normal(NormalFocus::Dock(slot))
            if self.dock.slot(slot).active == Some(PaneKind::Agents))
    }

    pub fn toggle_agents_pane(&mut self) {
        if let Some(slot) = self.dock.slot_of(PaneKind::Agents)
            && self.dock.slot(slot).open
            && self.dock.slot(slot).active == Some(PaneKind::Agents)
        {
            let focused_here = self.focus_target() == FocusTarget::Normal(NormalFocus::Dock(slot));
            let is_narrow = self
                .last_dock_layout
                .get()
                .is_some_and(|layout| !layout.is_wide);
            if is_narrow && !focused_here {
                self.set_normal_focus(NormalFocus::Dock(slot));
                return;
            }
            _ = self.dock.close_pane(PaneKind::Agents);
            if focused_here {
                self.set_normal_focus(NormalFocus::Primary);
            }
            self.flush_ui_state();
            return;
        }
        let default_slot = self.tui_config.layout.panes.agents;
        let slot = self.dock.open_pane(PaneKind::Agents, default_slot);
        self.set_normal_focus(NormalFocus::Dock(slot));
        self.flush_ui_state();
    }

    /// Projects active sessions and background tasks into ordered rows for the `Agents` sidebar:
    /// Root -> Attached sessions -> Active / Waiting subagents -> Active plugin tasks ->
    /// collapsible `Finished` group.
    #[must_use]
    pub fn agents_pane_rows(&self) -> Vec<AgentsRow> {
        let now = self.task_clock_now();
        let focused = self.focused_target();
        let mut rows = Vec::new();

        let root = self.root_session();
        rows.push(AgentsRow {
            kind: AgentsRowKind::Root,
            label: "Root".to_owned(),
            status: if root.is_busy() {
                AgentsRowStatus::Running
            } else {
                AgentsRowStatus::Idle
            },
            is_focused_session: *focused == SessionTarget::Root,
            has_unread: root.has_unread(),
            has_pending_permission: self.pending_permission_for(&SessionTarget::Root).is_some(),
            elapsed: root
                .activity
                .elapsed_turn_secs(now)
                .map(Duration::from_secs),
            detail: None,
            task_record_index: None,
        });

        for id in self.sessions.attached_targets() {
            let target = SessionTarget::Attached(id.clone());
            if let Some(session) = self.session(&target) {
                rows.push(AgentsRow {
                    kind: AgentsRowKind::Attached(id.clone()),
                    label: id,
                    status: if session.is_busy() {
                        AgentsRowStatus::Running
                    } else {
                        AgentsRowStatus::Idle
                    },
                    is_focused_session: *focused == target,
                    has_unread: session.has_unread(),
                    has_pending_permission: self.pending_permission_for(&target).is_some(),
                    elapsed: session
                        .activity
                        .elapsed_turn_secs(now)
                        .map(Duration::from_secs),
                    detail: None,
                    task_record_index: None,
                });
            }
        }

        let records = self.tasks.records();
        for (idx, record) in records.iter().enumerate() {
            if record.is_active() && matches!(record.id, TaskId::Subagent(_)) {
                rows.push(self.project_task_row(idx, record, now));
            }
        }
        for (idx, record) in records.iter().enumerate() {
            if record.is_active() && matches!(record.id, TaskId::Plugin { .. }) {
                rows.push(self.project_task_row(idx, record, now));
            }
        }

        let finished_counts = self.tasks.finished_counts();
        let finished_total =
            finished_counts.completed + finished_counts.failed + finished_counts.cancelled;
        if finished_total > 0 {
            rows.push(AgentsRow {
                kind: AgentsRowKind::FinishedGroup {
                    expanded: self.agents_pane.finished_expanded,
                    counts: finished_counts,
                },
                label: "Finished".to_owned(),
                status: if finished_counts.failed > 0 {
                    AgentsRowStatus::Failed
                } else {
                    AgentsRowStatus::Completed
                },
                is_focused_session: false,
                has_unread: false,
                has_pending_permission: false,
                elapsed: None,
                detail: None,
                task_record_index: None,
            });
            if self.agents_pane.finished_expanded {
                for (idx, record) in records.iter().enumerate() {
                    if record.is_finished() {
                        rows.push(self.project_task_row(idx, record, now));
                    }
                }
            }
        }

        rows
    }

    fn project_task_row(
        &self,
        record_idx: usize,
        record: &BackgroundTaskRecord,
        now: std::time::Instant,
    ) -> AgentsRow {
        let (kind, is_focused_session, has_unread, has_pending_permission) = match &record.id {
            TaskId::Subagent(name) => {
                let target = SessionTarget::Subagent(name.clone());
                (
                    AgentsRowKind::Subagent(name.clone()),
                    *self.focused_target() == target,
                    self.session(&target)
                        .is_some_and(SessionViewState::has_unread),
                    self.pending_permission_for(&target).is_some(),
                )
            }
            TaskId::Plugin {
                plugin_name,
                task_id,
            } => (
                AgentsRowKind::PluginTask {
                    plugin_name: plugin_name.clone(),
                    task_id: task_id.clone(),
                },
                false,
                false,
                false,
            ),
        };
        let status = match record.state {
            TaskState::Running(_) => AgentsRowStatus::Running,
            TaskState::Waiting => AgentsRowStatus::Waiting,
            TaskState::Completed => AgentsRowStatus::Completed,
            TaskState::Cancelled => AgentsRowStatus::Cancelled,
            TaskState::Failed(_) => AgentsRowStatus::Failed,
        };
        AgentsRow {
            kind,
            label: record.name.clone(),
            status,
            is_focused_session,
            has_unread,
            has_pending_permission,
            elapsed: Some(record.elapsed(now)),
            detail: record.live_summary(),
            task_record_index: Some(record_idx),
        }
    }

    pub(super) fn activate_agents_row(&mut self, row_idx: usize) {
        let rows = self.agents_pane_rows();
        let Some(row) = rows.get(row_idx) else {
            return;
        };
        self.agents_pane.selected = row_idx;
        match &row.kind {
            AgentsRowKind::Root => {
                _ = self.focus_session(SessionTarget::Root);
                self.set_normal_focus(NormalFocus::Primary);
            }
            AgentsRowKind::Attached(id) => {
                if self.focus_session(SessionTarget::Attached(id.clone())) {
                    self.set_normal_focus(NormalFocus::Primary);
                }
            }
            AgentsRowKind::Subagent(name) => {
                let name = name.clone();
                if self.focus_subagent(&name) {
                    self.set_normal_focus(NormalFocus::Primary);
                }
            }
            AgentsRowKind::PluginTask { .. } => {
                if let Some(record_idx) = row.task_record_index {
                    _ = self.open_task_preview(record_idx);
                }
            }
            AgentsRowKind::FinishedGroup { .. } => {
                self.agents_pane.toggle_finished();
            }
        }
    }

    pub(super) fn handle_agents_pane_single_key(
        &mut self,
        slot: DockSlot,
        key: KeyEvent,
    ) -> Option<AppAction> {
        let rows = self.agents_pane_rows();
        self.agents_pane.clamp_selection(rows.len());

        match (key.code, key.modifiers) {
            (KeyCode::Esc, KeyModifiers::NONE) => {
                self.set_normal_focus(NormalFocus::Primary);
                None
            }
            (KeyCode::Char('q'), KeyModifiers::NONE) => {
                _ = self.dock.close_pane(PaneKind::Agents);
                if self.normal_focus == NormalFocus::Dock(slot) {
                    self.set_normal_focus(NormalFocus::Primary);
                }
                self.flush_ui_state();
                None
            }
            (KeyCode::Up, KeyModifiers::NONE) | (KeyCode::Char('p'), KeyModifiers::CONTROL) => {
                self.agents_pane.select_prev(rows.len());
                None
            }
            (KeyCode::Down, KeyModifiers::NONE) | (KeyCode::Char('n'), KeyModifiers::CONTROL) => {
                self.agents_pane.select_next(rows.len());
                None
            }
            (KeyCode::Right, KeyModifiers::NONE) => {
                if let Some(row) = rows.get(self.agents_pane.selected)
                    && matches!(
                        row.kind,
                        AgentsRowKind::FinishedGroup {
                            expanded: false,
                            ..
                        }
                    )
                {
                    self.agents_pane.finished_expanded = true;
                }
                None
            }
            (KeyCode::Left, KeyModifiers::NONE) => {
                if let Some(row) = rows.get(self.agents_pane.selected)
                    && (matches!(
                        row.kind,
                        AgentsRowKind::FinishedGroup { expanded: true, .. }
                    ) || (row.status.is_finished() && self.agents_pane.finished_expanded))
                {
                    self.agents_pane.finished_expanded = false;
                    let new_rows = self.agents_pane_rows();
                    self.agents_pane.clamp_selection(new_rows.len());
                }
                None
            }
            (KeyCode::Enter, KeyModifiers::NONE) => {
                let selected = self.agents_pane.selected;
                self.activate_agents_row(selected);
                None
            }
            (KeyCode::Char('k'), KeyModifiers::NONE) => {
                let row = rows.get(self.agents_pane.selected)?;
                let record_idx = row.task_record_index?;
                let record = self.tasks.records().get(record_idx)?;
                record
                    .is_active()
                    .then(|| AppAction::CancelTask(record.id.clone()))
            }
            (KeyCode::Char('x'), KeyModifiers::NONE) => {
                let row = rows.get(self.agents_pane.selected)?;
                match row.kind {
                    AgentsRowKind::FinishedGroup { .. } => {
                        let dismissed = self.tasks.dismiss_all_finished();
                        if !dismissed.is_empty() {
                            self.agents_pane.finished_expanded = false;
                            self.finish_task_list_mutation(None, dismissed);
                        }
                    }
                    _ => {
                        if let Some(record_idx) = row.task_record_index
                            && let Some(removed) = self.tasks.dismiss_record(record_idx)
                        {
                            self.finish_task_list_mutation(None, vec![removed]);
                        }
                    }
                }
                let new_rows = self.agents_pane_rows();
                self.agents_pane.clamp_selection(new_rows.len());
                None
            }
            _ if is_help_shortcut(key) => {
                self.open_help_overlay(None);
                None
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ox_core::agent::AgentEvent;
    use ox_core::client::Usage;
    use ox_core::plugin::PluginTaskEvent;
    use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};
    use ox_protocol::plugin::TaskStartedParams;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::AgentsRowKind;
    use crate::app::{
        AppAction, DockSlot, FocusTarget, NormalFocus, SessionTarget, SessionViewState, TaskId,
    };
    use crate::render::hit_map::HitTarget;
    use crate::render::ui::render;
    use crate::test_support::{alt, buffer_text, key, test_app};

    fn spawn_subagent(name: &str, state: TeammateState) -> TeamEvent {
        TeamEvent::Spawned(TeammateSnapshot {
            name: name.into(),
            description: "worker".into(),
            profile: None,
            model: "test-model".into(),
            reasoning_effort: None,
            context_window: None,
            usage: Usage::default(),
            lifecycle: SpawnLifecycle::OneShot,
            state,
            turns: 1,
            session_id: None,
        })
    }

    #[test]
    fn agents_pane_projects_root_attached_subagents_plugins_and_finished_group() {
        let mut app = test_app();
        _ = app.insert_session(
            SessionTarget::Attached("peer-1".into()),
            SessionViewState::new("test-model"),
        );
        app.apply_team_event(spawn_subagent("alpha", TeammateState::Running));
        app.apply_team_event(spawn_subagent("done-agent", TeammateState::Completed));
        app.apply_plugin_task_event(PluginTaskEvent::Started {
            plugin_name: "demo".into(),
            params: TaskStartedParams {
                task_id: "t1".into(),
                kind: "shell".into(),
                label: "build".into(),
                description: None,
                output_path: None,
                agent_id: None,
                session_id: None,
            },
        });

        let rows = app.agents_pane_rows();
        let kinds: Vec<&AgentsRowKind> = rows.iter().map(|r| &r.kind).collect();
        assert_eq!(kinds[0], &AgentsRowKind::Root);
        assert_eq!(kinds[1], &AgentsRowKind::Attached("peer-1".into()));
        assert_eq!(kinds[2], &AgentsRowKind::Subagent("alpha".into()));
        assert_eq!(
            kinds[3],
            &AgentsRowKind::PluginTask {
                plugin_name: "demo".into(),
                task_id: "t1".into(),
            }
        );
        assert!(matches!(
            kinds[4],
            AgentsRowKind::FinishedGroup {
                expanded: false,
                ..
            }
        ));
        assert_eq!(rows.len(), 5);
    }

    #[test]
    fn unfocused_session_marks_unread_and_focus_clears_it() {
        let mut app = test_app();
        app.apply_team_event(spawn_subagent("alpha", TeammateState::Running));
        let target = SessionTarget::Subagent("alpha".into());

        assert!(!app.session(&target).expect("subagent").has_unread());
        app.apply_agent_event_for(&target, AgentEvent::TextDelta("hello".into()));
        assert!(app.session(&target).expect("subagent").has_unread());

        assert!(app.focus_subagent("alpha"));
        assert!(!app.session(&target).expect("subagent").has_unread());
    }

    #[test]
    fn agents_pane_keyboard_navigation_cancel_dismiss_and_focus_ring() {
        let mut app = test_app();
        app.apply_team_event(spawn_subagent("alpha", TeammateState::Running));
        app.apply_team_event(spawn_subagent("done-agent", TeammateState::Completed));

        assert_eq!(app.handle_key(alt('a')), None);
        assert!(app.is_agents_pane_open());
        assert!(app.is_agents_pane_focused());

        assert_eq!(app.handle_key(key(KeyCode::Down)), None);
        assert_eq!(app.agents_pane().selected, 1);

        assert_eq!(
            app.handle_key(key(KeyCode::Char('k'))),
            Some(AppAction::CancelTask(TaskId::Subagent("alpha".into())))
        );

        assert_eq!(app.handle_key(key(KeyCode::Down)), None);
        assert_eq!(app.agents_pane().selected, 2);
        assert_eq!(app.handle_key(key(KeyCode::Right)), None);
        assert!(app.agents_pane().finished_expanded);
        assert_eq!(app.agents_pane_rows().len(), 4);
        assert_eq!(app.handle_key(key(KeyCode::Left)), None);
        assert!(!app.agents_pane().finished_expanded);

        assert_eq!(app.handle_key(key(KeyCode::Char('x'))), None);
        assert_eq!(app.agents_pane_rows().len(), 2);

        assert_eq!(app.handle_key(alt(']')), None);
        assert_eq!(
            app.focus_target(),
            FocusTarget::Normal(NormalFocus::Primary)
        );
        assert_eq!(app.handle_key(alt('[')), None);
        assert_eq!(
            app.focus_target(),
            FocusTarget::Normal(NormalFocus::Dock(DockSlot::Left))
        );

        assert_eq!(app.handle_key(key(KeyCode::Up)), None);
        assert_eq!(app.handle_key(key(KeyCode::Down)), None);
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert_eq!(
            *app.focused_target(),
            SessionTarget::Subagent("alpha".into())
        );
        assert_eq!(
            app.focus_target(),
            FocusTarget::Normal(NormalFocus::Primary)
        );

        assert_eq!(app.handle_key(alt('[')), None);
        assert_eq!(app.handle_key(key(KeyCode::Char('q'))), None);
        assert!(!app.is_agents_pane_open());
        assert_eq!(
            app.focus_target(),
            FocusTarget::Normal(NormalFocus::Primary)
        );
    }

    #[test]
    fn agents_dock_suppresses_task_strip_when_wide_and_falls_back_when_narrow() {
        let mut app = test_app();
        app.apply_team_event(spawn_subagent("alpha", TeammateState::Running));
        app.toggle_agents_pane();
        app.focus_composer();

        let has_task_chip = |app: &crate::app::App, w: u16, h: u16| {
            let hits = app.hit_map().borrow();
            (0..h).any(|y| (0..w).any(|x| hits.hit_test(x, y) == Some(HitTarget::TaskChip(0))))
        };

        let mut wide = Terminal::new(TestBackend::new(120, 30)).expect("wide");
        wide.draw(|frame| render(&app, frame)).expect("draw wide");
        assert!(!has_task_chip(&app, 120, 30));
        assert!(!app.focus_task_strip());

        let mut narrow_tall = Terminal::new(TestBackend::new(80, 30)).expect("narrow tall");
        narrow_tall
            .draw(|frame| render(&app, frame))
            .expect("draw narrow tall");
        assert!(!has_task_chip(&app, 80, 30));

        let mut narrow_short = Terminal::new(TestBackend::new(80, 12)).expect("narrow short");
        narrow_short
            .draw(|frame| render(&app, frame))
            .expect("draw narrow short");
        assert!(has_task_chip(&app, 80, 12));
        assert!(app.focus_task_strip());
        assert!(app.dock().left.open);
    }

    #[test]
    fn agents_pane_renders_rows_handles_clicks_and_preserves_mouse_scroll() {
        let mut app = test_app();
        for idx in 0..8 {
            app.apply_team_event(spawn_subagent(&format!("w{idx}"), TeammateState::Running));
        }
        app.toggle_agents_pane();

        let mut terminal = Terminal::new(TestBackend::new(120, 10)).expect("term");
        terminal.draw(|frame| render(&app, frame)).expect("render");
        let rendered = buffer_text(terminal.backend().buffer());
        assert!(rendered.contains("Root") && rendered.contains("w0"));

        let (row_x, row_y) = {
            let hits = app.hit_map().borrow();
            (0..10)
                .find_map(|y| {
                    (0..120).find_map(|x| {
                        (hits.hit_test(x, y) == Some(HitTarget::AgentRow(1))).then_some((x, y))
                    })
                })
                .expect("AgentRow(1) hit")
        };

        let wheel = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: row_x,
            row: row_y,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(app.handle_mouse(wheel), None);
        let scrolled_offset = app.agents_pane().scroll.offset();
        assert!(scrolled_offset > 0);
        terminal
            .draw(|frame| render(&app, frame))
            .expect("re-render after wheel");
        assert_eq!(
            app.agents_pane().scroll.offset(),
            scrolled_offset,
            "render must not snap wheel scroll back to selected row"
        );

        let down = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: row_x,
            row: row_y,
            modifiers: KeyModifiers::NONE,
        };
        let up = MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: row_x,
            row: row_y,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(app.handle_mouse(down), None);
        assert_eq!(app.handle_mouse(up), None);
        assert!(matches!(app.focused_target(), SessionTarget::Subagent(_)));
    }
}
