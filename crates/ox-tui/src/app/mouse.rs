//! Mouse hit-testing, scroll, and click handlers for [`App`].

use std::mem;
use std::time::{Duration, Instant};

use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Position;

use super::diff_pane::DIFF_HSCROLL_STEP;
use super::dock::{DockSlot, PaneKind};
use super::resume::ResumeOutcome;
use super::{
    App, AppAction, DividerAxis, EntryViewerSource, FullscreenMode, LastClick, MouseGesture,
    NormalFocus, SessionTarget, TranscriptEntry,
};
use crate::hints::HINT_ID_COLLAPSED_TOOLS;
use crate::input::overlay::{Overlay, OverlayOutcome};
use crate::notices::{DEFAULT_TOAST_DURATION, NoticeSeverity};
use crate::render::hit_map::{
    EntryViewerFooterAction, HitTarget, PluginViewFooterAction, ResumeFooterAction,
    RewindFooterAction, TaskPreviewFooterAction, WelcomeAction,
};
use crate::render::plugin_view_types::CachedHitAction;
use crate::render::selection::{SelectionRange, clamp_to_rect, extract_selected_text};
use crate::render::ui::MIN_PRIMARY_ROWS;

const DOUBLE_CLICK_THRESHOLD: Duration = Duration::from_millis(400);

enum DockClickOutcome {
    Handled(Option<AppAction>),
    Unhandled,
}

impl App {
    /// Ignores events while mouse capture is disabled or `Shift` is held so terminals can perform
    /// native text selection.
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Option<AppAction> {
        let now = self.task_clock_now();
        self.handle_mouse_at(mouse, now)
    }

    pub fn handle_mouse_at(&mut self, mouse: MouseEvent, now: Instant) -> Option<AppAction> {
        if !self.mouse_capture() || mouse.modifiers.contains(KeyModifiers::SHIFT) {
            self.mouse_gesture = MouseGesture::Idle;
            return None;
        }

        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.handle_left_button_down(mouse, now);
                None
            }

            MouseEventKind::Drag(MouseButton::Left) => {
                self.handle_left_button_drag(mouse, now);
                None
            }

            MouseEventKind::Up(MouseButton::Left) => self.handle_left_button_up(mouse, now),

            MouseEventKind::Down(MouseButton::Right) => {
                self.mouse_gesture = MouseGesture::Idle;
                self.last_click = None;
                None
            }

            MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown
            | MouseEventKind::ScrollLeft
            | MouseEventKind::ScrollRight => {
                self.mouse_gesture = MouseGesture::Idle;
                self.clear_pending_chord_at(now);
                let cleared_pending_quit = self.clear_pending_quit_at(now);
                self.last_click = None;
                self.dispatch_mouse_event(mouse, now, cleared_pending_quit)
            }

            _ => None,
        }
    }

    fn handle_left_button_down(&mut self, mouse: MouseEvent, now: Instant) {
        self.clear_pending_chord_at(now);
        let divider_hit = if self.fullscreen.is_none() && self.overlay.is_none() {
            self.hit_map()
                .borrow()
                .hit_test(mouse.column, mouse.row)
                .and_then(|t| match t {
                    HitTarget::DockDivider(slot) => Some(slot),
                    _ => None,
                })
        } else {
            None
        };
        if let Some(slot) = divider_hit {
            let axis = if slot.is_horizontal_split() {
                DividerAxis::Horizontal
            } else {
                DividerAxis::Vertical
            };
            let container = self.last_frame_area.get();
            let start_pos = match axis {
                DividerAxis::Horizontal => mouse.column,
                DividerAxis::Vertical => mouse.row,
            };
            self.mouse_gesture = MouseGesture::DraggingDivider {
                slot,
                axis,
                container,
                start_pos,
                initial_ratio: self.dock.slot(slot).ratio,
                moved: false,
            };
            return;
        }
        let region = self
            .hit_map()
            .borrow()
            .selectable_region_at(mouse.column, mouse.row)
            .unwrap_or_else(|| self.screen_snapshot.borrow().area);
        self.mouse_gesture = MouseGesture::PendingClick {
            anchor: Position::new(mouse.column, mouse.row),
            region,
            modifiers: mouse.modifiers,
        };
    }

    fn handle_left_button_drag(&mut self, mouse: MouseEvent, now: Instant) {
        let pos = Position::new(mouse.column, mouse.row);
        match self.mouse_gesture {
            MouseGesture::DraggingDivider {
                slot,
                axis,
                container,
                start_pos,
                initial_ratio,
                moved,
            } => {
                let cur_pos = match axis {
                    DividerAxis::Horizontal => mouse.column,
                    DividerAxis::Vertical => mouse.row,
                };
                let now_moved = moved || cur_pos != start_pos;
                self.mouse_gesture = MouseGesture::DraggingDivider {
                    slot,
                    axis,
                    container,
                    start_pos,
                    initial_ratio,
                    moved: now_moved,
                };
                if now_moved {
                    self.apply_divider_drag(
                        slot,
                        axis,
                        container,
                        start_pos,
                        cur_pos,
                        initial_ratio,
                    );
                }
            }
            MouseGesture::PendingClick { anchor, region, .. } if pos != anchor => {
                if region.width > 0 && region.height > 0 {
                    self.mouse_gesture = MouseGesture::Selecting {
                        anchor: clamp_to_rect(anchor, region),
                        focus: clamp_to_rect(pos, region),
                        region,
                    };
                    self.clear_pending_chord_at(now);
                    self.last_click = None;
                }
            }
            MouseGesture::Selecting { anchor, region, .. } => {
                self.mouse_gesture = MouseGesture::Selecting {
                    anchor,
                    focus: clamp_to_rect(pos, region),
                    region,
                };
            }
            MouseGesture::Idle | MouseGesture::PendingClick { .. } => {}
        }
    }

    fn handle_left_button_up(&mut self, mouse: MouseEvent, now: Instant) -> Option<AppAction> {
        let release = Position::new(mouse.column, mouse.row);
        match mem::replace(&mut self.mouse_gesture, MouseGesture::Idle) {
            MouseGesture::DraggingDivider { slot, moved, .. } => {
                self.clear_pending_chord_at(now);
                _ = self.clear_pending_quit_at(now);
                if moved {
                    self.last_click = None;
                    self.flush_ui_state();
                } else if self.is_double_click(HitTarget::DockDivider(slot), now) {
                    let layout_cfg = self.tui_config.layout.clone();
                    if self.dock.reset_ratio(slot, &layout_cfg) {
                        self.flush_ui_state();
                    }
                }
                None
            }

            MouseGesture::PendingClick {
                anchor, modifiers, ..
            } if release == anchor => {
                self.clear_pending_chord_at(now);
                let cleared_pending_quit = self.clear_pending_quit_at(now);
                let click = MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: anchor.x,
                    row: anchor.y,
                    modifiers,
                };
                self.dispatch_mouse_event(click, now, cleared_pending_quit)
            }

            MouseGesture::PendingClick { anchor, region, .. }
            | MouseGesture::Selecting { anchor, region, .. } => {
                self.clear_pending_chord_at(now);
                _ = self.clear_pending_quit_at(now);
                self.last_click = None;
                let range = SelectionRange::new(anchor, clamp_to_rect(release, region), region)?;
                let text = extract_selected_text(&self.screen_snapshot.borrow(), range);
                text.bytes()
                    .any(|b| b != b'\n')
                    .then_some(AppAction::CopyToClipboard(text))
            }

            MouseGesture::Idle => None,
        }
    }

    fn dispatch_mouse_event(
        &mut self,
        mouse: MouseEvent,
        now: Instant,
        cleared_pending_quit: bool,
    ) -> Option<AppAction> {
        if self.fullscreen.is_some() {
            return self.handle_fullscreen_mouse(mouse, now);
        }
        if self.overlay.is_some() {
            return self.handle_overlay_mouse(mouse, now);
        }
        if self.active_session().composer.active_trigger.is_some() {
            return self.handle_trigger_mouse(mouse, now, cleared_pending_quit);
        }
        self.handle_main_mouse(mouse, now, cleared_pending_quit)
    }

    fn handle_fullscreen_mouse(&mut self, mouse: MouseEvent, now: Instant) -> Option<AppAction> {
        if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
            self.clear_fullscreen_notice();
        }
        match self.fullscreen {
            Some(FullscreenMode::Rewind(_)) => self.handle_rewind_mouse(mouse, now),
            Some(FullscreenMode::Resume(_)) => self.handle_resume_mouse(mouse, now),
            Some(FullscreenMode::PluginView(_)) => self.handle_plugin_view_mouse(mouse, now),
            Some(FullscreenMode::TaskPreview(_)) => self.handle_task_preview_mouse(mouse),
            Some(FullscreenMode::EntryViewer(_)) => self.handle_entry_viewer_mouse(mouse),
            None => None,
        }
    }

    fn handle_rewind_mouse(&mut self, mouse: MouseEvent, now: Instant) -> Option<AppAction> {
        let step = self.tui_config.input.mouse.scroll_lines;
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                if let Some(FullscreenMode::Rewind(state)) = &self.fullscreen {
                    state.scroll_by(step, matches!(mouse.kind, MouseEventKind::ScrollUp));
                }
                None
            }

            MouseEventKind::Down(MouseButton::Left) => {
                let hit = self.hit_map().borrow().hit_test(mouse.column, mouse.row);
                match hit {
                    Some(HitTarget::RewindTurn(idx)) => {
                        let Some(FullscreenMode::Rewind(state)) = self.fullscreen.as_mut() else {
                            return None;
                        };
                        if !state.select_turn(idx) {
                            return None;
                        }
                        if self.is_double_click(HitTarget::RewindTurn(idx), now) {
                            return self.confirm_rewind();
                        }
                        None
                    }

                    Some(HitTarget::TranscriptToggleEntry(idx)) => {
                        self.last_click = None;
                        let entries = &self.sessions.active().transcript.entries;
                        let is_tool_call =
                            matches!(entries.get(idx), Some(TranscriptEntry::ToolCall { .. }));
                        if idx < entries.len()
                            && let Some(FullscreenMode::Rewind(state)) = self.fullscreen.as_mut()
                        {
                            state.expand.toggle_entry(idx);
                            if is_tool_call {
                                self.mark_hint_feature_used(HINT_ID_COLLAPSED_TOOLS);
                            }
                        }
                        None
                    }

                    Some(HitTarget::TranscriptShowAll(idx)) => {
                        self.last_click = None;
                        _ = self.open_entry_viewer(EntryViewerSource::Rewind, idx);
                        None
                    }

                    Some(HitTarget::RewindAction(RewindFooterAction::ToggleExpand)) => {
                        self.last_click = None;
                        if let Some(FullscreenMode::Rewind(state)) = self.fullscreen.as_mut() {
                            state.expand.toggle_all();
                            self.mark_hint_feature_used(HINT_ID_COLLAPSED_TOOLS);
                        }
                        None
                    }

                    Some(HitTarget::RewindAction(RewindFooterAction::Rewind)) => {
                        self.last_click = None;
                        self.confirm_rewind()
                    }

                    Some(HitTarget::RewindAction(RewindFooterAction::Fork)) => {
                        self.last_click = None;
                        self.fork_rewind()
                    }

                    Some(HitTarget::RewindAction(RewindFooterAction::Cancel)) => {
                        self.last_click = None;
                        self.cancel_rewind();
                        None
                    }

                    _ => {
                        self.last_click = None;
                        None
                    }
                }
            }

            _ => None,
        }
    }

    fn handle_resume_mouse(&mut self, mouse: MouseEvent, now: Instant) -> Option<AppAction> {
        let step = self.tui_config.input.mouse.scroll_lines;

        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let over_preview = self
                    .hit_map()
                    .borrow()
                    .hit_test_matching(mouse.column, mouse.row, |t| {
                        matches!(t, HitTarget::ResumePreviewPane)
                    })
                    .is_some();
                let Some(FullscreenMode::Resume(state)) = self.fullscreen.as_mut() else {
                    return None;
                };
                if state.renaming.is_some() || state.confirm_delete.is_some() {
                    return None;
                }
                let up = matches!(mouse.kind, MouseEventKind::ScrollUp);
                if over_preview {
                    state.scroll_preview(step, up);
                } else {
                    let delta = if up { -1 } else { 1 };
                    state.move_selection(delta, self.env.session_store.as_ref());
                }
                None
            }

            MouseEventKind::Down(MouseButton::Left) => {
                self.handle_resume_click(mouse.column, mouse.row, now)
            }

            _ => None,
        }
    }

    fn handle_resume_click(&mut self, col: u16, row: u16, now: Instant) -> Option<AppAction> {
        let hit = self.hit_map().borrow().hit_test(col, row);
        let active_session_id = self.sessions.active().meta.session_id.as_deref();
        let store = self.env.session_store.as_ref();

        let Some(FullscreenMode::Resume(state)) = self.fullscreen.as_mut() else {
            return None;
        };
        if state.renaming.is_some() {
            return None;
        }
        if state.confirm_delete.is_some() {
            if let Some(HitTarget::ResumeAction(ResumeFooterAction::ConfirmDelete(yes))) = hit {
                state.confirm_delete(yes, store);
                self.last_click = None;
            }
            return None;
        }

        let outcome = match hit {
            Some(HitTarget::ResumeChevron(idx)) => {
                self.last_click = None;
                _ = state.toggle_expand_row(idx, store);
                return None;
            }

            Some(HitTarget::ResumeSessionRow(idx)) => {
                if !state.select_row(idx, store) {
                    return None;
                }
                if self.is_double_click(HitTarget::ResumeSessionRow(idx), now) {
                    let Some(FullscreenMode::Resume(state)) = self.fullscreen.as_mut() else {
                        return None;
                    };
                    let selected = state.confirm_selected();
                    return self.apply_resume_outcome(selected);
                }
                return None;
            }

            Some(
                HitTarget::ResumeScopeToggle
                | HitTarget::ResumeAction(ResumeFooterAction::ToggleScope),
            ) => {
                state.toggle_scope(store);
                self.last_click = None;
                ResumeOutcome::Continue
            }

            Some(
                HitTarget::ResumeArchiveToggle
                | HitTarget::ResumeAction(ResumeFooterAction::CycleArchiveFilter),
            ) => {
                state.cycle_archive_filter(store);
                self.last_click = None;
                ResumeOutcome::Continue
            }

            Some(HitTarget::ResumeAction(action)) => {
                self.last_click = None;
                match action {
                    ResumeFooterAction::Resume => state.confirm_selected(),
                    ResumeFooterAction::TogglePreview => {
                        state.toggle_preview(store);
                        ResumeOutcome::Continue
                    }
                    ResumeFooterAction::Fork => state.fork_selected(),
                    ResumeFooterAction::Rename => {
                        state.start_rename();
                        ResumeOutcome::Continue
                    }
                    ResumeFooterAction::ToggleArchive => {
                        state.toggle_archive_selected(active_session_id, store);
                        ResumeOutcome::Continue
                    }
                    ResumeFooterAction::Delete => {
                        state.request_delete(active_session_id);
                        ResumeOutcome::Continue
                    }
                    ResumeFooterAction::Close => ResumeOutcome::Close,
                    ResumeFooterAction::ToggleScope
                    | ResumeFooterAction::CycleArchiveFilter
                    | ResumeFooterAction::ConfirmDelete(_) => ResumeOutcome::Continue,
                }
            }

            _ => {
                self.last_click = None;
                ResumeOutcome::Continue
            }
        };

        self.apply_resume_outcome(outcome)
    }

    fn is_double_click(&mut self, target: HitTarget, now: Instant) -> bool {
        if let Some(ref last) = self.last_click
            && last.target == target
            && now.saturating_duration_since(last.at) <= DOUBLE_CLICK_THRESHOLD
        {
            self.last_click = None;
            return true;
        }
        self.last_click = Some(LastClick { target, at: now });
        false
    }

    fn handle_plugin_view_mouse(&mut self, mouse: MouseEvent, now: Instant) -> Option<AppAction> {
        let step = self.tui_config.input.mouse.scroll_lines;
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                if let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_ref() {
                    state
                        .scroll
                        .scroll_by(step, matches!(mouse.kind, MouseEventKind::ScrollUp));
                }
                None
            }

            MouseEventKind::Down(MouseButton::Left) => {
                self.last_click = None;
                let hit = self.hit_map().borrow().hit_test(mouse.column, mouse.row);
                match hit {
                    Some(HitTarget::PluginViewTab(idx)) => {
                        if let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_mut() {
                            state.select_tab(idx);
                        }
                        None
                    }

                    Some(HitTarget::PluginViewFilter(idx)) => {
                        let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_ref()
                        else {
                            return None;
                        };
                        state.select_filter_action(idx)
                    }

                    Some(HitTarget::PluginViewBodyRegion(idx)) => {
                        let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_ref()
                        else {
                            return None;
                        };
                        let action = state
                            .active_tab()
                            .and_then(|tab| tab.regions.get(idx))
                            .map(|region| region.action.clone())?;
                        match action {
                            CachedHitAction::SlashCommand(cmd) => {
                                _ = self.take_fullscreen();
                                self.dispatch_slash_input(cmd.command_name())
                            }
                            CachedHitAction::Reinvoke(args) => Some(state.invoke_action(args)),
                            CachedHitAction::Inspect(message) => {
                                self.set_fullscreen_notice_at(
                                    NoticeSeverity::Info,
                                    message,
                                    DEFAULT_TOAST_DURATION,
                                    now,
                                );
                                None
                            }
                        }
                    }

                    Some(HitTarget::PluginViewAction(PluginViewFooterAction::CycleFilter)) => {
                        let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_ref()
                        else {
                            return None;
                        };
                        state.cycle_filter_action(true)
                    }

                    Some(HitTarget::PluginViewAction(PluginViewFooterAction::Copy)) => {
                        let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_ref()
                        else {
                            return None;
                        };
                        state.copy_action()
                    }

                    Some(HitTarget::PluginViewAction(PluginViewFooterAction::Refresh)) => {
                        let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_ref()
                        else {
                            return None;
                        };
                        Some(state.refresh_action())
                    }

                    Some(HitTarget::PluginViewAction(PluginViewFooterAction::Close)) => {
                        _ = self.take_fullscreen();
                        None
                    }

                    _ => None,
                }
            }

            _ => None,
        }
    }

    fn handle_task_preview_mouse(&mut self, mouse: MouseEvent) -> Option<AppAction> {
        let step = self.tui_config.input.mouse.scroll_lines;
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll_by(step, matches!(mouse.kind, MouseEventKind::ScrollUp));
                }
                None
            }

            MouseEventKind::Down(MouseButton::Left) => {
                self.last_click = None;
                let hit = self.hit_map().borrow().hit_test(mouse.column, mouse.row);
                match hit {
                    Some(HitTarget::TranscriptToggleEntry(idx)) => {
                        let mut toggled_tool_call = false;
                        if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut()
                            && let Some(record) =
                                self.tasks.records().iter().find(|r| r.id == state.task_id)
                        {
                            let start = record.evicted_entries();
                            let end = start.saturating_add(record.entries.len());
                            if (start..end).contains(&idx) {
                                state.expand.toggle_entry(idx);
                                toggled_tool_call = matches!(
                                    record.entries.get(idx - start),
                                    Some(TranscriptEntry::ToolCall { .. })
                                );
                            }
                        }
                        if toggled_tool_call {
                            self.mark_hint_feature_used(HINT_ID_COLLAPSED_TOOLS);
                        }
                        None
                    }

                    Some(HitTarget::TranscriptShowAll(idx)) => {
                        _ = self.open_entry_viewer(EntryViewerSource::TaskPreview, idx);
                        None
                    }

                    Some(HitTarget::TaskPreviewAction(TaskPreviewFooterAction::ToggleExpand)) => {
                        if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() {
                            state.expand.toggle_all();
                            self.mark_hint_feature_used(HINT_ID_COLLAPSED_TOOLS);
                        }
                        None
                    }

                    Some(HitTarget::TaskPreviewAction(TaskPreviewFooterAction::SwitchNext)) => {
                        self.switch_task_preview(1);
                        None
                    }

                    Some(HitTarget::TaskPreviewAction(TaskPreviewFooterAction::Kill)) => {
                        self.cancel_previewed_task()
                    }

                    Some(HitTarget::CodeBlockCopy(idx)) => self.copy_code_block_hit(idx),

                    Some(HitTarget::TaskPreviewAction(TaskPreviewFooterAction::Close)) => {
                        self.close_task_preview();
                        None
                    }

                    _ => None,
                }
            }

            _ => None,
        }
    }

    fn handle_entry_viewer_mouse(&mut self, mouse: MouseEvent) -> Option<AppAction> {
        let step = self.tui_config.input.mouse.scroll_lines;
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                if let Some(FullscreenMode::EntryViewer(state)) = self.fullscreen.as_ref() {
                    state
                        .scroll
                        .scroll_by(step, matches!(mouse.kind, MouseEventKind::ScrollUp));
                }
                None
            }

            MouseEventKind::Down(MouseButton::Left) => {
                self.last_click = None;
                let hit = self.hit_map().borrow().hit_test(mouse.column, mouse.row);
                match hit {
                    Some(HitTarget::EntryViewerAction(EntryViewerFooterAction::Copy)) => {
                        let Some(FullscreenMode::EntryViewer(state)) = self.fullscreen.as_ref()
                        else {
                            return None;
                        };
                        state.copy_action()
                    }

                    Some(HitTarget::EntryViewerAction(EntryViewerFooterAction::Close)) => {
                        self.close_entry_viewer();
                        None
                    }

                    _ => None,
                }
            }

            _ => None,
        }
    }

    fn handle_overlay_mouse(&mut self, mouse: MouseEvent, now: Instant) -> Option<AppAction> {
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = matches!(mouse.kind, MouseEventKind::ScrollUp);
                let mut selection_moved = false;
                if let Some(active) = self.overlay.as_mut() {
                    match active.overlay {
                        Overlay::Select { .. } | Overlay::Help { .. } => {
                            active.overlay.move_selection(if up { -1 } else { 1 });
                            selection_moved = true;
                        }
                        Overlay::Info { .. }
                        | Overlay::Inspector(_)
                        | Overlay::Confirm { .. }
                        | Overlay::Permission { .. } => {
                            let step = self.tui_config.input.mouse.scroll_lines;
                            active.overlay.scroll(step, up);
                        }
                        Overlay::Input { .. } => {}
                    }
                }
                if selection_moved {
                    self.sync_theme_preview();
                }
                None
            }

            MouseEventKind::Down(MouseButton::Left) => {
                self.last_click = None;
                let (hit, inside_surface) = {
                    let hits = self.hit_map().borrow();
                    (
                        hits.hit_test(mouse.column, mouse.row),
                        hits.hit_test_matching(mouse.column, mouse.row, |t| {
                            matches!(t, HitTarget::OverlaySurface)
                        })
                        .is_some(),
                    )
                };

                let outcome = match (self.overlay.as_mut().map(|a| &mut a.overlay), hit) {
                    (
                        Some(overlay @ Overlay::Confirm { .. }),
                        Some(HitTarget::ConfirmButton(choice)),
                    ) => overlay.confirm_choice(choice),
                    (
                        Some(overlay @ Overlay::Permission { .. }),
                        Some(HitTarget::PermissionButton(choice)),
                    ) => overlay.permission_choice(choice),
                    (
                        Some(overlay @ (Overlay::Select { .. } | Overlay::Help { .. })),
                        Some(HitTarget::OverlayListRow(idx)),
                    ) => overlay.select_filtered_row(idx),
                    (Some(Overlay::Inspector(state)), Some(HitTarget::OverlayListRow(idx))) => {
                        state.click_row(idx);
                        return None;
                    }
                    _ if inside_surface => return None,
                    _ => Some(OverlayOutcome::Dismissed),
                };

                outcome.and_then(|outcome| self.complete_overlay(&outcome, now))
            }

            _ => None,
        }
    }

    fn handle_trigger_mouse(
        &mut self,
        mouse: MouseEvent,
        now: Instant,
        cleared_pending_quit: bool,
    ) -> Option<AppAction> {
        let (hit, inside_popup) = {
            let hits = self.hit_map().borrow();
            (
                hits.hit_test(mouse.column, mouse.row),
                hits.hit_test_matching(mouse.column, mouse.row, |t| {
                    matches!(t, HitTarget::CompletionPopup)
                })
                .is_some(),
            )
        };

        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                if inside_popup {
                    if let Some(trigger) =
                        self.active_session_mut().composer.active_trigger.as_mut()
                    {
                        if matches!(mouse.kind, MouseEventKind::ScrollUp) {
                            trigger.select_prev();
                        } else {
                            trigger.select_next();
                        }
                    }
                    return None;
                }
                self.handle_main_mouse(mouse, now, cleared_pending_quit)
            }

            MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight if !inside_popup => {
                self.handle_main_mouse(mouse, now, cleared_pending_quit)
            }

            MouseEventKind::Down(MouseButton::Left) => {
                self.last_click = None;
                if let Some(HitTarget::CompletionRow(idx)) = hit {
                    self.accept_trigger_candidate(idx, now);
                    return None;
                }
                if !inside_popup {
                    self.active_session_mut().composer.clear_trigger();
                }
                None
            }

            _ => None,
        }
    }

    fn handle_main_mouse(
        &mut self,
        mouse: MouseEvent,
        now: Instant,
        cleared_pending_quit: bool,
    ) -> Option<AppAction> {
        let step = self.tui_config.input.mouse.scroll_lines;
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = matches!(mouse.kind, MouseEventKind::ScrollUp);
                let dock_slot = self
                    .hit_map()
                    .borrow()
                    .hit_test_matching(mouse.column, mouse.row, |t| {
                        matches!(t, HitTarget::DockPane(_))
                    })
                    .and_then(|t| match t {
                        HitTarget::DockPane(slot) => Some(slot),
                        _ => None,
                    });
                match dock_slot.and_then(|slot| self.dock.slot(slot).active) {
                    Some(PaneKind::SideChat) => self.scroll_side_chat(step, up),
                    Some(PaneKind::Diff) => self.scroll_diff_pane(step, up),
                    Some(PaneKind::Agents) => self.agents_pane.scroll.scroll_by(step, up),
                    None => self.active_session().transcript.scroll_by(step, up),
                }
                None
            }

            MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight => {
                let left = matches!(mouse.kind, MouseEventKind::ScrollLeft);
                let over_diff = self
                    .hit_map()
                    .borrow()
                    .hit_test_matching(mouse.column, mouse.row, |t| {
                        matches!(t, HitTarget::DockPane(_))
                    })
                    .is_some_and(|t| match t {
                        HitTarget::DockPane(slot) => {
                            self.dock.slot(slot).active == Some(PaneKind::Diff)
                        }
                        _ => false,
                    });
                if over_diff {
                    self.diff_pane.scroll_x_by(DIFF_HSCROLL_STEP, left);
                }
                None
            }

            MouseEventKind::Down(MouseButton::Left) => {
                self.handle_main_click(mouse.column, mouse.row, now, cleared_pending_quit)
            }

            _ => None,
        }
    }

    fn apply_divider_drag(
        &mut self,
        slot: DockSlot,
        axis: DividerAxis,
        container: ratatui::layout::Rect,
        start_pos: u16,
        cur_pos: u16,
        initial_ratio: f32,
    ) {
        let span = match axis {
            DividerAxis::Horizontal => container.width,
            DividerAxis::Vertical => container.height,
        };
        if span == 0 {
            return;
        }
        let span_f = f32::from(span);
        let delta = f32::from(cur_pos) - f32::from(start_pos);
        let raw_ratio = match slot {
            DockSlot::Left => initial_ratio + delta / span_f,
            DockSlot::Right | DockSlot::Bottom => initial_ratio - delta / span_f,
        };
        let max_by_primary = match slot {
            DockSlot::Left | DockSlot::Right => {
                let other_slot = if slot == DockSlot::Left {
                    DockSlot::Right
                } else {
                    DockSlot::Left
                };
                let other_cols = self
                    .last_dock_layout
                    .get()
                    .and_then(|l| l.slot_rect(other_slot))
                    .map_or(0, |r| r.width.saturating_add(1));
                let max_cols = container.width.saturating_sub(
                    self.tui_config
                        .layout
                        .min_primary_cols
                        .saturating_add(1)
                        .saturating_add(other_cols),
                );
                (f32::from(max_cols) / span_f).max(slot.min_ratio())
            }
            DockSlot::Bottom => {
                let max_rows = container
                    .height
                    .saturating_sub(MIN_PRIMARY_ROWS.saturating_add(1));
                (f32::from(max_rows) / span_f).max(slot.min_ratio())
            }
        };
        let clamped = slot.clamp_ratio(raw_ratio).min(max_by_primary);
        _ = self.dock.set_ratio(slot, clamped);
    }

    fn handle_main_click(
        &mut self,
        col: u16,
        row: u16,
        now: Instant,
        cleared_pending_quit: bool,
    ) -> Option<AppAction> {
        self.last_click = None;
        let (hit, dock_slot) = {
            let hits = self.hit_map().borrow();
            let slot = hits
                .hit_test_matching(col, row, |t| matches!(t, HitTarget::DockPane(_)))
                .and_then(|t| match t {
                    HitTarget::DockPane(slot) => Some(slot),
                    _ => None,
                });
            (hits.hit_test(col, row), slot)
        };

        if let DockClickOutcome::Handled(action) = self.handle_dock_click(hit.as_ref(), dock_slot) {
            return action;
        }
        if let Some(HitTarget::StatuslineCommand(cmd)) = hit {
            return self.dispatch_slash_input(cmd.command_name());
        }
        if matches!(hit, Some(HitTarget::TaskFinishedToggle)) {
            _ = self.toggle_finished_tasks_group();
            return None;
        }
        self.focus_composer();
        match hit {
            Some(HitTarget::JumpToBottom) => {
                self.active_session().transcript.scroll.scroll_to_bottom();
            }
            Some(HitTarget::SessionModeBadge) => {
                return self.cycle_session_mode();
            }
            Some(HitTarget::SessionBreadcrumbRoot) => {
                _ = self.focus_session(SessionTarget::Root);
            }
            Some(HitTarget::FocusPendingPermission(target)) => match target {
                SessionTarget::Subagent(name) => {
                    _ = self.focus_subagent(&name);
                }
                other => {
                    _ = self.focus_session(other);
                }
            },
            Some(HitTarget::WelcomeSession(idx)) if self.is_welcome_visible() => {
                return self
                    .env
                    .recent_sessions
                    .get(idx)
                    .map(|session| AppAction::SwitchSession(session.id.clone()));
            }
            Some(HitTarget::WelcomeAction(action)) if self.is_welcome_visible() => {
                return self.dispatch_welcome_action(action);
            }
            Some(HitTarget::CodeBlockCopy(idx)) => {
                return self.copy_code_block_hit(idx);
            }
            Some(HitTarget::TaskChip(idx)) => {
                _ = self.open_or_focus_task(idx);
            }
            Some(HitTarget::NoticeBar) if !cleared_pending_quit => {
                self.handle_notice_bar_click(now);
            }
            Some(HitTarget::TranscriptShowAll(idx))
                if idx >= self.active_session().transcript.visible_start() =>
            {
                _ = self.open_entry_viewer(EntryViewerSource::Transcript, idx);
            }
            Some(HitTarget::TranscriptToggleEntry(idx))
                if idx >= self.active_session().transcript.visible_start() =>
            {
                self.toggle_transcript_entry_click(idx);
            }
            Some(HitTarget::TranscriptToggleFocusGroup(anchor))
                if anchor >= self.active_session().transcript.visible_start() =>
            {
                self.toggle_focus_group(anchor);
            }
            _ => {}
        }
        None
    }

    fn handle_dock_click(
        &mut self,
        hit: Option<&HitTarget>,
        dock_slot: Option<DockSlot>,
    ) -> DockClickOutcome {
        if let Some(&HitTarget::DockTab { slot, pane }) = hit {
            if self.dock.activate_tab(slot, pane) {
                self.diff_pane.visible = self.dock.is_pane_active(PaneKind::Diff);
                if let Some(side) = self.side_chat.as_mut() {
                    side.visible = self.dock.is_pane_active(PaneKind::SideChat);
                }
                self.set_normal_focus(NormalFocus::Dock(slot));
                self.flush_ui_state();
            }
            return DockClickOutcome::Handled(None);
        }
        if let Some(&HitTarget::DockClose(slot)) = hit {
            if self.dock.close_slot(slot) {
                self.diff_pane.visible = self.dock.is_pane_active(PaneKind::Diff);
                if let Some(side) = self.side_chat.as_mut() {
                    side.visible = self.dock.is_pane_active(PaneKind::SideChat);
                }
                if self.normal_focus == NormalFocus::Dock(slot) {
                    self.set_normal_focus(NormalFocus::Primary);
                }
                self.flush_ui_state();
            }
            return DockClickOutcome::Handled(None);
        }
        let Some(slot) = dock_slot else {
            return DockClickOutcome::Unhandled;
        };
        match self.dock.slot(slot).active {
            Some(PaneKind::SideChat) => DockClickOutcome::Handled(self.handle_side_chat_click(hit)),
            Some(PaneKind::Diff) => {
                _ = self.focus_diff_pane();
                let action = match hit {
                    Some(&HitTarget::DiffFileRow(idx)) => {
                        self.select_diff_file(idx);
                        None
                    }
                    Some(HitTarget::DiffScopeToggle) => Some(self.toggle_diff_scope()),
                    _ => None,
                };
                DockClickOutcome::Handled(action)
            }
            Some(PaneKind::Agents) => {
                self.set_normal_focus(NormalFocus::Dock(slot));
                if let Some(&HitTarget::AgentRow(idx)) = hit {
                    self.activate_agents_row(idx);
                }
                DockClickOutcome::Handled(None)
            }
            None => DockClickOutcome::Unhandled,
        }
    }

    fn handle_side_chat_click(&mut self, hit: Option<&HitTarget>) -> Option<AppAction> {
        _ = self.focus_side_chat();
        match hit {
            Some(HitTarget::SideChatJumpToBottom) => {
                if let Some(side) = self.side_chat.as_mut() {
                    side.scroll.scroll_to_bottom();
                }
                None
            }
            Some(&HitTarget::CodeBlockCopy(idx)) => self.copy_code_block_hit(idx),
            Some(&HitTarget::TranscriptShowAll(idx)) => {
                _ = self.open_entry_viewer(EntryViewerSource::SideChat, idx);
                None
            }
            Some(&HitTarget::TranscriptToggleEntry(idx)) => {
                if let Some(side) = self.side_chat.as_mut() {
                    let is_tool_call = matches!(
                        side.entries.get(idx),
                        Some(TranscriptEntry::ToolCall { .. })
                    );
                    side.toggle_entry_expanded(idx);
                    if is_tool_call {
                        self.mark_hint_feature_used(HINT_ID_COLLAPSED_TOOLS);
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn is_welcome_visible(&self) -> bool {
        if *self.focused_target() != SessionTarget::Root {
            return false;
        }
        let transcript = &self.active_session().transcript;
        transcript.entries.is_empty()
            && transcript.hidden_turns() == 0
            && self.tui_config.show_welcome
    }

    fn dispatch_welcome_action(&mut self, action: WelcomeAction) -> Option<AppAction> {
        if let Some(command) = action.slash_command() {
            return self.dispatch_slash_input(command);
        }
        match action {
            WelcomeAction::Mode => self.cycle_session_mode(),
            WelcomeAction::ShellHint => {
                if self.input().is_empty() {
                    self.set_input(self.tui_config.input.triggers.shell.to_string());
                }
                None
            }
            _ => None,
        }
    }

    fn dispatch_slash_input(&mut self, command: &str) -> Option<AppAction> {
        let prefix = self.command_prefix();
        let input = format!("{prefix}{command}");
        let effect = self.dispatch_command(&input)?;
        self.apply_command_effect(effect)
    }

    fn toggle_transcript_entry_click(&mut self, idx: usize) {
        let is_tool_call = matches!(
            self.active_session().transcript.entries.get(idx),
            Some(TranscriptEntry::ToolCall { .. })
        );
        self.toggle_entry_expanded(idx);
        if is_tool_call {
            self.mark_hint_feature_used(HINT_ID_COLLAPSED_TOOLS);
        }
    }

    fn copy_code_block_hit(&self, idx: usize) -> Option<AppAction> {
        self.hit_map()
            .borrow()
            .code_block(idx)
            .map(|hit| AppAction::CopyCodeBlock {
                block: hit.id,
                text: hit.code.clone(),
            })
    }
}
