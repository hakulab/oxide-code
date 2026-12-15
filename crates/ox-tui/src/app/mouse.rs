//! Mouse hit-testing, scroll, and click handlers for [`App`].

use std::time::{Duration, Instant};

use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

use super::resume::ResumeOutcome;
use super::{App, AppAction, FullscreenMode, LastClick};
use crate::input::overlay::{Overlay, OverlayOutcome};
use crate::render::hit_map::{
    HitTarget, PluginViewFooterAction, ResumeFooterAction, RewindFooterAction,
    SubagentPreviewFooterAction,
};

/// Maximum interval between two left-clicks on the same target to trigger a double-click action.
const DOUBLE_CLICK_THRESHOLD: Duration = Duration::from_millis(400);

impl App {
    /// Handles a terminal mouse event and returns any [`AppAction`] for the runner to execute.
    ///
    /// Events with `Shift` held are ignored so terminals can perform native text selection.
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Option<AppAction> {
        self.handle_mouse_at(mouse, Instant::now())
    }

    /// Handles a terminal mouse event at an explicit monotonic timestamp `now`.
    pub fn handle_mouse_at(&mut self, mouse: MouseEvent, now: Instant) -> Option<AppAction> {
        if mouse.modifiers.contains(KeyModifiers::SHIFT) {
            return None;
        }
        if !matches!(
            mouse.kind,
            MouseEventKind::Down(MouseButton::Left)
                | MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
        ) {
            return None;
        }
        self.pending_quit = None;
        if matches!(
            mouse.kind,
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
        ) {
            self.last_click = None;
        }

        if self.fullscreen.is_some() {
            return self.handle_fullscreen_mouse(mouse, now);
        }
        if self.overlay.is_some() {
            return self.handle_overlay_mouse(mouse, now);
        }
        if self.composer.active_trigger.is_some() {
            return self.handle_trigger_mouse(mouse);
        }
        self.handle_main_mouse(mouse)
    }

    fn handle_fullscreen_mouse(&mut self, mouse: MouseEvent, now: Instant) -> Option<AppAction> {
        match self.fullscreen {
            Some(FullscreenMode::Rewind(_)) => self.handle_rewind_mouse(mouse, now),
            Some(FullscreenMode::Resume(_)) => self.handle_resume_mouse(mouse, now),
            Some(FullscreenMode::PluginView(_)) => self.handle_plugin_view_mouse(mouse),
            Some(FullscreenMode::SubagentPreview(_)) => self.handle_subagent_preview_mouse(mouse),
            None => None,
        }
    }

    fn handle_subagent_preview_mouse(&mut self, mouse: MouseEvent) -> Option<AppAction> {
        let step = self.tui_config.input.mouse.scroll_lines;
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                if let Some(FullscreenMode::SubagentPreview(state)) = self.fullscreen.as_ref() {
                    state.scroll_by(step, matches!(mouse.kind, MouseEventKind::ScrollUp));
                }
                None
            }

            MouseEventKind::Down(MouseButton::Left) => {
                self.last_click = None;
                let hit = self.hit_map().borrow().hit_test(mouse.column, mouse.row);
                match hit {
                    Some(
                        HitTarget::TranscriptToggleExpand
                        | HitTarget::SubagentPreviewAction(SubagentPreviewFooterAction::ToggleExpand),
                    ) => {
                        if let Some(FullscreenMode::SubagentPreview(state)) =
                            self.fullscreen.as_mut()
                        {
                            state.expanded = !state.expanded;
                        }
                        None
                    }

                    Some(HitTarget::SubagentPreviewAction(
                        SubagentPreviewFooterAction::SwitchNext,
                    )) => {
                        self.switch_subagent_preview(1);
                        None
                    }

                    Some(HitTarget::SubagentPreviewAction(
                        SubagentPreviewFooterAction::Message,
                    )) => {
                        self.start_subagent_preview_message();
                        None
                    }

                    Some(HitTarget::SubagentPreviewAction(SubagentPreviewFooterAction::Kill)) => {
                        self.cancel_previewed_subagent()
                    }

                    Some(HitTarget::SubagentPreviewAction(SubagentPreviewFooterAction::Close)) => {
                        self.close_subagent_preview();
                        None
                    }

                    _ => None,
                }
            }

            _ => None,
        }
    }

    fn handle_plugin_view_mouse(&mut self, mouse: MouseEvent) -> Option<AppAction> {
        let step = self.tui_config.input.mouse.scroll_lines;
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                if let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_mut() {
                    state.scroll_by(step, matches!(mouse.kind, MouseEventKind::ScrollUp));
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

                    Some(HitTarget::PluginViewAction(PluginViewFooterAction::CycleFilter)) => {
                        let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_ref()
                        else {
                            return None;
                        };
                        state.cycle_filter_action(true)
                    }

                    Some(HitTarget::PluginViewAction(PluginViewFooterAction::Refresh)) => {
                        let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_ref()
                        else {
                            return None;
                        };
                        Some(state.refresh_action())
                    }

                    Some(HitTarget::PluginViewAction(PluginViewFooterAction::Close)) => {
                        self.fullscreen = None;
                        None
                    }

                    _ => None,
                }
            }

            _ => None,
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

                    Some(
                        HitTarget::TranscriptToggleExpand
                        | HitTarget::RewindAction(RewindFooterAction::ToggleExpand),
                    ) => {
                        self.last_click = None;
                        self.transcript.expanded = !self.transcript.expanded;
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
                    state.move_selection(
                        delta,
                        self.session.cwd.as_deref(),
                        self.session.session_store.as_ref(),
                    );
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
        let cwd = self.session.cwd.as_deref();
        let active_session_id = self.session.session_id.as_deref();
        let store = self.session.session_store.as_ref();

        let Some(FullscreenMode::Resume(state)) = self.fullscreen.as_mut() else {
            return None;
        };
        if state.renaming.is_some() {
            return None;
        }
        if state.confirm_delete.is_some() {
            if let Some(HitTarget::ResumeAction(ResumeFooterAction::ConfirmDelete(yes))) = hit {
                state.confirm_delete(yes, cwd, store);
                self.last_click = None;
            }
            return None;
        }

        let outcome = match hit {
            Some(HitTarget::ResumeChevron(idx)) => {
                self.last_click = None;
                _ = state.toggle_expand_row(idx, cwd, store);
                return None;
            }

            Some(HitTarget::ResumeSessionRow(idx)) => {
                if !state.select_row(idx, cwd, store) {
                    return None;
                }
                if self.is_double_click(HitTarget::ResumeSessionRow(idx), now) {
                    let cwd = self.session.cwd.as_deref();
                    let Some(FullscreenMode::Resume(state)) = self.fullscreen.as_mut() else {
                        return None;
                    };
                    let selected = state.confirm_selected(cwd);
                    return self.apply_resume_outcome(selected);
                }
                return None;
            }

            Some(
                HitTarget::ResumeScopeToggle
                | HitTarget::ResumeAction(ResumeFooterAction::ToggleScope),
            ) => {
                state.toggle_scope(cwd, store);
                self.last_click = None;
                ResumeOutcome::Continue
            }

            Some(HitTarget::ResumeAction(action)) => {
                self.last_click = None;
                match action {
                    ResumeFooterAction::Resume => state.confirm_selected(cwd),
                    ResumeFooterAction::TogglePreview => {
                        state.toggle_preview(cwd, store);
                        ResumeOutcome::Continue
                    }
                    ResumeFooterAction::Fork => state.fork_selected(cwd),
                    ResumeFooterAction::Rename => {
                        state.start_rename(cwd);
                        ResumeOutcome::Continue
                    }
                    ResumeFooterAction::Delete => {
                        state.request_delete(cwd, active_session_id);
                        ResumeOutcome::Continue
                    }
                    ResumeFooterAction::Close => ResumeOutcome::Close,
                    ResumeFooterAction::ToggleScope | ResumeFooterAction::ConfirmDelete(_) => {
                        ResumeOutcome::Continue
                    }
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
        if let Some(last) = self.last_click
            && last.target == target
            && now.saturating_duration_since(last.at) <= DOUBLE_CLICK_THRESHOLD
        {
            self.last_click = None;
            return true;
        }
        self.last_click = Some(LastClick { target, at: now });
        false
    }

    fn handle_overlay_mouse(&mut self, mouse: MouseEvent, now: Instant) -> Option<AppAction> {
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = matches!(mouse.kind, MouseEventKind::ScrollUp);
                if let Some(active) = self.overlay.as_mut() {
                    match active.overlay {
                        Overlay::Select { .. } | Overlay::Palette { .. } => {
                            active.overlay.move_selection(if up { -1 } else { 1 });
                        }
                        Overlay::Info { .. } => {
                            let step = self.tui_config.input.mouse.scroll_lines;
                            active.overlay.scroll_info(step, up);
                        }
                        Overlay::Confirm { .. }
                        | Overlay::Permission { .. }
                        | Overlay::Input { .. } => {}
                    }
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
                        Some(HitTarget::PermissionChoice(choice)),
                    ) => overlay.permission_choice(choice),
                    (Some(overlay @ Overlay::Select { .. }), Some(HitTarget::SelectRow(idx)))
                    | (Some(overlay @ Overlay::Palette { .. }), Some(HitTarget::PaletteRow(idx))) => {
                        overlay.select_filtered_row(idx)
                    }
                    _ if inside_surface => return None,
                    _ => Some(OverlayOutcome::Dismissed),
                };

                outcome.and_then(|outcome| self.complete_overlay(outcome, now))
            }

            _ => None,
        }
    }

    fn handle_trigger_mouse(&mut self, mouse: MouseEvent) -> Option<AppAction> {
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
                    if let Some(trigger) = self.composer.active_trigger.as_mut() {
                        if matches!(mouse.kind, MouseEventKind::ScrollUp) {
                            trigger.select_prev();
                        } else {
                            trigger.select_next();
                        }
                    }
                    return None;
                }
                self.handle_main_mouse(mouse)
            }

            MouseEventKind::Down(MouseButton::Left) => {
                self.last_click = None;
                if let Some(HitTarget::CompletionRow(idx)) = hit {
                    self.accept_trigger_candidate(idx);
                    return None;
                }
                if !inside_popup {
                    self.composer.clear_trigger();
                }
                None
            }

            _ => None,
        }
    }

    fn handle_main_mouse(&mut self, mouse: MouseEvent) -> Option<AppAction> {
        let step = self.tui_config.input.mouse.scroll_lines;
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = matches!(mouse.kind, MouseEventKind::ScrollUp);
                let (over_side, over_transcript) = {
                    let hits = self.hit_map().borrow();
                    let side = hits
                        .hit_test_matching(mouse.column, mouse.row, |t| {
                            matches!(t, HitTarget::SideChatPane)
                        })
                        .is_some();
                    let main = hits.is_empty()
                        || hits
                            .hit_test_matching(mouse.column, mouse.row, |t| {
                                matches!(t, HitTarget::TranscriptPane)
                            })
                            .is_some();
                    (side, main)
                };
                if over_side {
                    self.scroll_side_chat(step, up);
                } else if over_transcript {
                    self.transcript.scroll_by(step, up);
                }
                None
            }

            MouseEventKind::Down(MouseButton::Left) => {
                self.last_click = None;
                let (hit, inside_side) = {
                    let hits = self.hit_map().borrow();
                    (
                        hits.hit_test(mouse.column, mouse.row),
                        hits.hit_test_matching(mouse.column, mouse.row, |t| {
                            matches!(t, HitTarget::SideChatPane)
                        })
                        .is_some(),
                    )
                };
                if inside_side {
                    self.unfocus_subagent_strip();
                    _ = self.focus_side_chat();
                    if matches!(hit, Some(HitTarget::TranscriptToggleExpand)) {
                        self.transcript.expanded = !self.transcript.expanded;
                    }
                    return None;
                }
                if self.is_side_chat_focused() {
                    self.unfocus_side_chat();
                }
                match hit {
                    Some(HitTarget::SubagentChip(idx)) => {
                        _ = self.open_subagent_preview(idx);
                    }
                    Some(HitTarget::TranscriptToggleExpand) => {
                        self.unfocus_subagent_strip();
                        self.transcript.expanded = !self.transcript.expanded;
                    }
                    Some(HitTarget::AttachmentChip(idx))
                        if !self.is_busy() && idx < self.composer.pending_attachments.len() =>
                    {
                        self.unfocus_subagent_strip();
                        self.composer.pending_attachments.remove(idx);
                    }
                    _ => {
                        self.unfocus_subagent_strip();
                    }
                }
                None
            }

            _ => None,
        }
    }
}
