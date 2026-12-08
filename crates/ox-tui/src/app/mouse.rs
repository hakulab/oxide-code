//! Mouse hit-testing, scroll, and click handlers for [`App`].

use std::time::{Duration, Instant};

use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

use super::{App, AppAction, FullscreenMode, LastClick};
use crate::input::overlay::{Overlay, OverlayOutcome};
use crate::render::hit_map::{HitTarget, ResumeFooterAction, RewindFooterAction};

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
            return self.handle_overlay_mouse(mouse);
        }
        if self.composer.active_trigger.is_some() {
            return self.handle_trigger_mouse(mouse);
        }
        self.handle_main_mouse(mouse)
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

    fn handle_fullscreen_mouse(&mut self, mouse: MouseEvent, now: Instant) -> Option<AppAction> {
        match self.fullscreen {
            Some(FullscreenMode::Rewind(_)) => self.handle_rewind_mouse(mouse, now),
            Some(FullscreenMode::Resume(_)) => self.handle_resume_mouse(mouse, now),
            None => None,
        }
    }

    fn handle_rewind_mouse(&mut self, mouse: MouseEvent, now: Instant) -> Option<AppAction> {
        let step = self.tui_config.input.mouse.scroll_lines;
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                if let Some(FullscreenMode::Rewind(state)) = &self.fullscreen {
                    state.scroll.set(state.scroll.get().saturating_add(step));
                    state.needs_scroll_to_selected.set(false);
                }
                None
            }

            MouseEventKind::ScrollDown => {
                if let Some(FullscreenMode::Rewind(state)) = &self.fullscreen {
                    state.scroll.set(state.scroll.get().saturating_sub(step));
                    state.needs_scroll_to_selected.set(false);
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
                        if idx >= state.turn_count {
                            return None;
                        }
                        state.selected_turn = idx;
                        state.needs_scroll_to_selected.set(false);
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
                let move_list = {
                    let Some(FullscreenMode::Resume(state)) = self.fullscreen.as_ref() else {
                        return None;
                    };
                    if state.renaming.is_some() || state.confirm_delete.is_some() {
                        return None;
                    }
                    let over_preview = self
                        .hit_map()
                        .borrow()
                        .hit_test_matching(mouse.column, mouse.row, |t| {
                            matches!(t, HitTarget::ResumePreviewPane)
                        })
                        .is_some();
                    if over_preview {
                        let current = state.preview_scroll.get();
                        let next = if matches!(mouse.kind, MouseEventKind::ScrollUp) {
                            current.saturating_sub(step)
                        } else {
                            current.saturating_add(step)
                        };
                        state.preview_scroll.set(next);
                        None
                    } else {
                        let filtered_len =
                            state.filtered_sessions(self.session.cwd.as_deref()).len();
                        let delta = if matches!(mouse.kind, MouseEventKind::ScrollUp) {
                            -1
                        } else {
                            1
                        };
                        Some((delta, filtered_len))
                    }
                };
                if let Some((delta, filtered_len)) = move_list {
                    self.move_resume_selection(delta, filtered_len);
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
        let cwd = self.session.cwd.as_deref();
        let (is_renaming, is_confirm_delete, filtered_len) = match self.fullscreen.as_ref() {
            Some(FullscreenMode::Resume(state)) => (
                state.renaming.is_some(),
                state.confirm_delete.is_some(),
                state.filtered_sessions(cwd).len(),
            ),
            _ => return None,
        };
        if is_renaming {
            return None;
        }
        let hit = self.hit_map().borrow().hit_test(col, row);
        if is_confirm_delete {
            if let Some(HitTarget::ResumeAction(ResumeFooterAction::ConfirmDelete(yes))) = hit {
                self.last_click = None;
                self.confirm_resume_delete(yes);
            }
            return None;
        }

        match hit {
            Some(HitTarget::ResumeSessionRow(idx)) => {
                if idx >= filtered_len {
                    return None;
                }
                if let Some(FullscreenMode::Resume(state)) = self.fullscreen.as_mut() {
                    state.notice = None;
                    state.selected = idx;
                }
                self.refresh_resume_preview();
                if self.is_double_click(HitTarget::ResumeSessionRow(idx), now) {
                    return self.confirm_resume_selected();
                }
                None
            }

            Some(
                HitTarget::ResumeScopeToggle
                | HitTarget::ResumeAction(ResumeFooterAction::ToggleScope),
            ) => {
                self.last_click = None;
                self.toggle_resume_scope();
                None
            }

            Some(HitTarget::ResumeAction(action)) => {
                self.last_click = None;
                match action {
                    ResumeFooterAction::Resume => self.confirm_resume_selected(),
                    ResumeFooterAction::TogglePreview => {
                        self.toggle_resume_preview();
                        None
                    }
                    ResumeFooterAction::Fork => self.fork_resume_selected(),
                    ResumeFooterAction::Rename => {
                        self.start_resume_rename();
                        None
                    }
                    ResumeFooterAction::Delete => {
                        self.request_resume_delete();
                        None
                    }
                    ResumeFooterAction::Close => {
                        self.fullscreen = None;
                        None
                    }
                    ResumeFooterAction::ToggleScope | ResumeFooterAction::ConfirmDelete(_) => None,
                }
            }

            _ => {
                self.last_click = None;
                None
            }
        }
    }

    fn handle_overlay_mouse(&mut self, mouse: MouseEvent) -> Option<AppAction> {
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let delta = if matches!(mouse.kind, MouseEventKind::ScrollUp) {
                    -1
                } else {
                    1
                };
                if let Some(active) = self.overlay.as_mut()
                    && matches!(
                        active.overlay,
                        Overlay::Select { .. } | Overlay::Palette { .. }
                    )
                {
                    active.overlay.move_selection(delta);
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
                    (Some(overlay @ Overlay::Select { .. }), Some(HitTarget::SelectRow(idx)))
                    | (Some(overlay @ Overlay::Palette { .. }), Some(HitTarget::PaletteRow(idx))) => {
                        overlay.select_filtered_row(idx)
                    }
                    _ if inside_surface => return None,
                    _ => Some(OverlayOutcome::Dismissed),
                };

                outcome.and_then(|outcome| self.complete_overlay(outcome))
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
                let over_transcript = {
                    let hits = self.hit_map().borrow();
                    hits.is_empty()
                        || hits
                            .hit_test_matching(mouse.column, mouse.row, |t| {
                                matches!(t, HitTarget::TranscriptPane)
                            })
                            .is_some()
                };
                if over_transcript {
                    if matches!(mouse.kind, MouseEventKind::ScrollUp) {
                        self.transcript.scroll = self.transcript.scroll.saturating_add(step);
                    } else {
                        self.transcript.scroll = self.transcript.scroll.saturating_sub(step);
                    }
                }
                None
            }

            MouseEventKind::Down(MouseButton::Left) => {
                self.last_click = None;
                let hit = self.hit_map().borrow().hit_test(mouse.column, mouse.row);
                match hit {
                    Some(HitTarget::TranscriptToggleExpand) => {
                        self.transcript.expanded = !self.transcript.expanded;
                    }
                    Some(HitTarget::AttachmentChip(idx))
                        if !self.is_busy() && idx < self.composer.pending_attachments.len() =>
                    {
                        self.composer.pending_attachments.remove(idx);
                    }
                    _ => {}
                }
                None
            }

            _ => None,
        }
    }
}
