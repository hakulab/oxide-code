//! Overlay stack and permission request queue management for [`App`].

use std::borrow::Cow;
use std::mem;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::commands::{CommandExecution, CommandSource};
use ox_core::context::format_context_breakdown_markdown;
use ox_core::hooks::PermissionDecision;
use ox_core::permissions::{PermissionDecisionScope, SessionMode, SessionPermissionCache};
use ox_core::session::SessionSummary;
use ox_core::tools::EXIT_PLAN_MODE_TOOL_NAME;
use ox_protocol::plugin::{
    HostActionInfo, HostCommandInfo, HostListCommandsResult, HostSelectParams, HostSelectResult,
    PluginServiceState,
};
use serde_json::Value;
use tokio::sync::oneshot;

use super::dispatch::is_plugin_allowed_action;
use super::types::{
    ActiveOverlay, FullscreenMode, OverlayKind, PERMISSION_GUARD_WINDOW, PERMISSION_TYPING_RECENCY,
    PluginLoadKind,
};
use super::{App, SessionTarget, first_line_compact};
use crate::input::inspector::{InspectorItem, InspectorStatus};
use crate::input::keymap::{CommandId, Keymap};
#[cfg(test)]
use crate::input::overlay::OverlayOutcome;
use crate::input::overlay::{
    HelpAction, HelpEntry, HelpSource, Overlay, PaletteTarget, SelectItem, is_text_cursor_edit_key,
};
use crate::input::plain_char;
use crate::notices::NoticeSeverity;
use crate::permissions::PendingPermissionRequest;

const PERMISSION_PENDING_NOTICE_KEY: &str = "permission.pending";

impl App {
    pub fn overlay(&self) -> Option<&Overlay> {
        self.overlay.as_ref().map(|active| &active.overlay)
    }

    #[must_use]
    pub(crate) const fn is_reverse_search_overlay(&self) -> bool {
        matches!(
            self.overlay,
            Some(ActiveOverlay {
                kind: OverlayKind::ReverseSearch { .. },
                ..
            })
        )
    }

    pub fn open_overlay(&mut self, overlay: Overlay) {
        self.open_overlay_with_kind(overlay, OverlayKind::Generic);
    }

    pub fn open_mode_picker(&mut self) {
        if self.guard_read_only_command() {
            return;
        }
        let meta = &self.active_session().meta;
        let current = meta.session_mode;
        let modes = SessionMode::available(meta.has_permission_classifier).to_vec();
        let selected = modes.iter().position(|&mode| mode == current).unwrap_or(0);
        let items: Vec<String> = modes
            .iter()
            .map(|&mode| {
                let name = mode.display_name();
                let marker = if mode == current { " (active)" } else { "" };
                let description = mode.description();
                format!("{name}{marker} — {description}")
            })
            .collect();
        let details = self.format_mode_picker_details();
        let current_name = current.display_name();
        let title = format!("Session Mode (current: {current_name})");
        self.open_overlay_with_kind(
            Overlay::select(title, items)
                .with_selected(selected)
                .with_details(details)
                .non_filterable(),
            OverlayKind::SessionModeSelect { modes },
        );
    }

    pub fn open_plugin_status_overlay(&mut self) {
        let state = self.build_plugin_inspector_state();
        self.open_overlay_with_kind(Overlay::inspector(state), OverlayKind::PluginInspector);
    }

    pub fn open_side_question(&mut self, question: &str) {
        let title = format!("btw: {question}");
        self.open_overlay_with_kind(Overlay::info(title, "", true), OverlayKind::SideQuestion);
    }

    pub fn append_side_question_delta(&mut self, delta: &str) {
        if let Some(ActiveOverlay {
            overlay: Overlay::Info { body, .. },
            kind: OverlayKind::SideQuestion,
        }) = self.overlay.as_mut()
        {
            body.push_str(delta);
        }
    }

    pub fn finish_side_question(&mut self, error: Option<&str>) {
        if let Some(ActiveOverlay {
            overlay: Overlay::Info {
                body, streaming, ..
            },
            kind: OverlayKind::SideQuestion,
        }) = self.overlay.as_mut()
        {
            *streaming = false;
            if let Some(err) = error {
                if !body.is_empty() {
                    body.push_str("\n\n");
                }
                body.push_str("Error: ");
                body.push_str(err);
            } else if body.is_empty() {
                body.push_str("(no response)");
            }
        }
    }

    #[must_use]
    pub const fn has_side_question_overlay(&self) -> bool {
        matches!(
            self.overlay,
            Some(ActiveOverlay {
                kind: OverlayKind::SideQuestion,
                ..
            })
        )
    }

    pub fn open_side_chat_list(&mut self, sessions: &[SessionSummary]) {
        let mut items = Vec::with_capacity(sessions.len());
        let mut session_ids = Vec::with_capacity(sessions.len());
        for session in sessions {
            let title = if session.title.trim().is_empty() {
                "(untitled)"
            } else {
                session.title.as_str()
            };
            let msg_word = crate::pluralize(session.message_count, "msg", "msgs");
            let count = session.message_count;
            let id = &session.id;
            items.push(format!("{title} ({count} {msg_word}) [{id}]"));
            session_ids.push(session.id.clone());
        }
        self.open_overlay_with_kind(
            Overlay::select("Side chats", items),
            OverlayKind::SideChatList { session_ids },
        );
    }

    pub(super) fn open_overlay_with_kind(&mut self, overlay: Overlay, kind: OverlayKind) {
        self.last_click = None;
        self.unfocus_task_strip();
        self.replace_overlay(Some(ActiveOverlay { overlay, kind }));
    }

    pub(super) fn sync_inspector(
        &mut self,
        matches_kind: impl Fn(&OverlayKind) -> bool,
        build: impl FnOnce(&Self) -> (Vec<InspectorItem>, Option<(InspectorStatus, String)>),
    ) {
        let active = matches!(
            self.overlay.as_ref(),
            Some(ActiveOverlay {
                overlay: Overlay::Inspector(_),
                kind,
            }) if matches_kind(kind)
        );
        if !active {
            return;
        }
        let (items, banner) = build(self);
        if let Some(ActiveOverlay {
            overlay: Overlay::Inspector(state),
            kind,
        }) = self.overlay.as_mut()
            && matches_kind(kind)
        {
            state.update_items(items, banner);
        }
    }

    pub(super) fn clear_overlay(&mut self) {
        self.replace_overlay(None);
    }

    #[must_use]
    pub(crate) fn has_active_permission_overlay(&self) -> bool {
        if let Some((_, req)) = self.permissions.active.as_ref() {
            debug_assert_eq!(&req.target, self.sessions.focused());
        }
        self.permissions.active.is_some()
            && matches!(
                self.overlay,
                Some(ActiveOverlay {
                    kind: OverlayKind::PermissionConfirm { .. },
                    ..
                })
            )
    }

    #[must_use]
    pub(crate) fn is_permission_guard_active(&self, now: Instant) -> bool {
        self.permission_guard_expiry()
            .is_some_and(|until| now < until)
    }

    #[must_use]
    pub(crate) const fn permission_guard_expiry(&self) -> Option<Instant> {
        match self.overlay {
            Some(ActiveOverlay {
                kind: OverlayKind::PermissionConfirm { guard_until },
                ..
            }) => guard_until,
            _ => None,
        }
    }

    pub(crate) fn expire_permission_guard(&mut self, now: Instant) -> bool {
        let Some(ActiveOverlay {
            kind: OverlayKind::PermissionConfirm { guard_until },
            ..
        }) = self.overlay.as_mut()
        else {
            return false;
        };
        if guard_until.is_some_and(|until| now >= until) {
            *guard_until = None;
            return true;
        }
        false
    }

    pub(super) fn extend_permission_guard(&mut self, now: Instant) {
        let Some(ActiveOverlay {
            kind: OverlayKind::PermissionConfirm { guard_until },
            ..
        }) = self.overlay.as_mut()
        else {
            return;
        };
        let Some(until) = *guard_until else {
            return;
        };
        if now >= until {
            *guard_until = None;
        } else {
            *guard_until = Some(now + PERMISSION_GUARD_WINDOW);
        }
    }

    pub(super) fn consume_guarded_permission_key(&mut self, key: KeyEvent, now: Instant) -> bool {
        let Some(ActiveOverlay {
            overlay,
            kind: OverlayKind::PermissionConfirm { guard_until },
        }) = self.overlay.as_mut()
        else {
            return false;
        };
        let Some(until) = *guard_until else {
            return false;
        };
        if now >= until {
            *guard_until = None;
            return false;
        }
        if is_continued_typing_key(key, overlay, &self.keymap) {
            *guard_until = Some(now + PERMISSION_GUARD_WINDOW);
        }
        true
    }

    pub(crate) fn notify_permission_pending(&mut self) {
        self.push_notice(
            PERMISSION_PENDING_NOTICE_KEY,
            NoticeSeverity::Warn,
            "Resolve the pending permission prompt first.",
        );
    }

    fn replace_overlay(&mut self, next: Option<ActiveOverlay>) {
        let replacing_with_permission = matches!(
            next,
            Some(ActiveOverlay {
                kind: OverlayKind::PermissionConfirm { .. },
                ..
            })
        );
        if self.has_active_permission_overlay() && !replacing_with_permission {
            self.notify_permission_pending();
            return;
        }
        let opening_overlay = next.is_some();
        self.cancel_mouse_gesture();
        let previous = mem::replace(&mut self.overlay, next);
        if opening_overlay {
            self.close_fullscreen();
        }
        match previous {
            Some(ActiveOverlay {
                kind: OverlayKind::ThemePicker { previous, .. },
                ..
            }) => {
                self.restore_theme(*previous);
            }
            Some(ActiveOverlay {
                kind: OverlayKind::HostSelect { reply_tx, .. },
                ..
            }) => {
                _ = reply_tx.send(HostSelectResult::cancelled());
            }
            _ => {}
        }
    }

    pub fn open_palette(&mut self) {
        let mut items = Vec::new();
        let mut targets = Vec::new();

        let prefix = self.command_prefix();
        for spec in self.commands.specs() {
            let name = &spec.name;
            let target = if spec.requires_args {
                PaletteTarget::Prefill(format!("{prefix}{name} "))
            } else {
                PaletteTarget::SlashCommand(spec.name.clone())
            };
            items.push(
                SelectItem::new(format!("{prefix}{name}"))
                    .with_description(spec.description.clone()),
            );
            targets.push(target);
        }

        for &action in CommandId::ALL {
            let mut item = SelectItem::new(action.name()).with_description(action.description());
            if let Some(shortcut) = self.format_key_sequences(action) {
                item = item.with_shortcut(shortcut);
            }
            items.push(item);
            targets.push(PaletteTarget::KeyAction(action));
        }

        self.open_overlay_with_kind(
            Overlay::select("Command Palette", items),
            OverlayKind::Palette { targets },
        );
    }

    /// Presents a plugin-initiated `host/select` inline picker overlay.
    ///
    /// Replies immediately with [`HostSelectResult::cancelled`] when a permission prompt owns the
    /// overlay slot, a fullscreen view is open, or the caller already dropped its receiver.
    pub(crate) fn open_host_select(
        &mut self,
        params: HostSelectParams,
        reply_tx: oneshot::Sender<HostSelectResult>,
    ) {
        if reply_tx.is_closed() || self.has_active_permission_overlay() || self.fullscreen.is_some()
        {
            _ = reply_tx.send(HostSelectResult::cancelled());
            return;
        }
        let mut item_ids = Vec::with_capacity(params.items.len());
        let mut items = Vec::with_capacity(params.items.len());
        for entry in params.items {
            item_ids.push(entry.id);
            items.push(SelectItem {
                label: entry.label,
                description: entry.description,
                shortcut: entry.shortcut,
                group: entry.group,
            });
        }
        self.open_overlay_with_kind(
            Overlay::select(params.title, items)
                .with_placeholder(params.placeholder)
                .with_allow_custom(params.allow_custom),
            OverlayKind::HostSelect { item_ids, reply_tx },
        );
    }

    /// Builds and sends the live slash-command and allowlisted keymap-action catalog for
    /// `host/list_commands`.
    pub(crate) fn handle_host_list_commands(
        &self,
        reply_tx: oneshot::Sender<HostListCommandsResult>,
    ) {
        let commands = self
            .commands
            .specs()
            .into_iter()
            .map(|spec| {
                let source = match &spec.source {
                    CommandSource::BuiltIn => "built_in".to_owned(),
                    CommandSource::Plugin(target) => {
                        if spec.inline_trigger.is_some() {
                            "skill".to_owned()
                        } else {
                            format!("plugin:{}", target.plugin)
                        }
                    }
                };
                let aliases = self
                    .commands
                    .aliases_for(&spec.name)
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
                HostCommandInfo {
                    name: spec.name.clone(),
                    description: spec.description.clone(),
                    usage: spec.usage.clone(),
                    requires_args: spec.requires_args,
                    source,
                    aliases,
                }
            })
            .collect();

        let actions = CommandId::ALL
            .iter()
            .copied()
            .filter(|&action| is_plugin_allowed_action(action))
            .map(|action| HostActionInfo {
                id: action.name().to_owned(),
                description: action.description().to_owned(),
                shortcut: self.format_key_sequences(action),
            })
            .collect();

        _ = reply_tx.send(HostListCommandsResult { commands, actions });
    }

    /// Replies cancelled to any active `host/select` overlay (used on TUI teardown).
    pub(crate) fn cancel_pending_host_select(&mut self) {
        if matches!(
            self.overlay,
            Some(ActiveOverlay {
                kind: OverlayKind::HostSelect { .. },
                ..
            })
        ) {
            self.clear_overlay();
        }
    }

    /// Dismisses an active `host/select` overlay whose caller already cancelled or dropped its
    /// response channel, returning `true` when an overlay was cleared.
    pub(crate) fn prune_cancelled_host_select(&mut self) -> bool {
        if matches!(
            self.overlay,
            Some(ActiveOverlay {
                kind: OverlayKind::HostSelect { ref reply_tx, .. },
                ..
            }) if reply_tx.is_closed()
        ) {
            self.clear_overlay();
            return true;
        }
        false
    }

    pub fn open_help_overlay(&mut self, initial_query: Option<&str>) {
        let mut entries = Vec::new();
        let prefix = self.command_prefix();

        for spec in self.commands.specs() {
            let source = match &spec.source {
                CommandSource::BuiltIn => HelpSource::BuiltIn,
                CommandSource::Plugin(target) => {
                    if spec.inline_trigger.is_some() {
                        HelpSource::Skill
                    } else {
                        HelpSource::Plugin(target.plugin.clone())
                    }
                }
            };
            let aliases = self
                .commands
                .aliases_for(&spec.name)
                .into_iter()
                .map(|alias| format!("{prefix}{alias}"))
                .collect();
            let action = if spec.name == "help" {
                None
            } else if spec.inline_trigger.is_some() || spec.requires_args || spec.usage.is_some() {
                Some(HelpAction::Prefill(format!("{prefix}{} ", spec.name)))
            } else if spec.execution == CommandExecution::Queued {
                Some(HelpAction::Prefill(format!("{prefix}{}", spec.name)))
            } else {
                Some(HelpAction::RunCommand(spec.name.clone()))
            };
            let shortcut = (spec.name == "help").then(|| "?".to_owned());
            entries.push(HelpEntry {
                name: format!("{prefix}{}", spec.name),
                source,
                description: spec.description.clone(),
                usage: spec.usage.clone(),
                aliases,
                shortcut,
                meta: Vec::new(),
                action,
            });
        }

        for &action in CommandId::ALL {
            let shortcut = self
                .format_key_sequences(action)
                .unwrap_or_else(|| "(unbound)".to_owned());
            entries.push(HelpEntry {
                name: action.name().to_owned(),
                source: HelpSource::Keybinding,
                description: action.description().to_owned(),
                usage: None,
                aliases: Vec::new(),
                shortcut: Some(shortcut),
                meta: Vec::new(),
                action: None,
            });
        }

        entries.push(HelpEntry {
            name: "help".to_owned(),
            source: HelpSource::Keybinding,
            description: "Open help overlay (when input is empty or on non-text panes)".to_owned(),
            usage: None,
            aliases: Vec::new(),
            shortcut: Some("?".to_owned()),
            meta: Vec::new(),
            action: None,
        });

        self.open_overlay(Overlay::help("Help", entries, initial_query, prefix));
    }

    fn format_key_sequences(&self, action: CommandId) -> Option<String> {
        let sequences = self.keymap.sequences_for(action);
        (!sequences.is_empty()).then(|| {
            sequences
                .into_iter()
                .map(|seq| seq.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        })
    }

    #[cfg(test)]
    pub const fn last_overlay_outcome(&self) -> Option<&OverlayOutcome> {
        self.last_overlay_outcome.as_ref()
    }

    /// Opens the permission overlay immediately if `request` targets the focused session and no
    /// overlay or prompt is active, or queues `request` otherwise.
    pub fn enqueue_permission_request(&mut self, mut request: PendingPermissionRequest) {
        if request.is_cancelled() {
            return;
        }
        if !self.sessions.contains(&request.target) {
            request.target = SessionTarget::Root;
        }
        if request.cache_target.is_cacheable()
            && let Some(decision) = self
                .permission_cache_for(&request.target)
                .and_then(|cache| cache.lookup(&request.as_permission_request()))
        {
            request.respond(decision);
            return;
        }
        if request.target != *self.sessions.focused()
            || self.permissions.active.is_some()
            || self.overlay.is_some()
        {
            self.permissions.queued.push_back(request);
        } else {
            let now = self.task_clock_now();
            self.activate_permission_request_at(request, now);
        }
    }

    /// Returns `(id, tool_name, arguments, reason)` for the active permission prompt of the
    /// focused session.
    #[must_use]
    pub fn active_permission_prompt(&self) -> Option<(u64, &str, &Value, Option<&str>)> {
        let (id, req) = self.permissions.active.as_ref()?;
        debug_assert_eq!(&req.target, self.sessions.focused());
        Some((*id, &req.tool_name, &req.arguments, req.reason.as_deref()))
    }

    /// Returns the first non-cancelled pending permission request targeting `target`, whether
    /// currently active or queued.
    #[must_use]
    pub fn pending_permission_for(
        &self,
        target: &SessionTarget,
    ) -> Option<&PendingPermissionRequest> {
        if let Some((_, active)) = self.permissions.active.as_ref()
            && active.target == *target
            && !active.is_cancelled()
        {
            return Some(active);
        }
        self.permissions
            .queued
            .iter()
            .find(|req| req.target == *target && !req.is_cancelled())
    }

    /// Returns `true` when any non-cancelled pending permission targets a session other than the
    /// currently focused one.
    #[must_use]
    pub fn has_unfocused_pending_permission(&self) -> bool {
        self.unfocused_pending_permission_count() > 0
    }

    /// Returns deduplicated session targets (in queue order) with at least one non-cancelled
    /// pending permission other than the currently focused session.
    #[must_use]
    pub fn unfocused_pending_permission_targets(&self) -> Vec<SessionTarget> {
        let focused = self.sessions.focused();
        let mut targets = Vec::new();
        for req in &self.permissions.queued {
            if req.is_cancelled() || req.target == *focused {
                continue;
            }
            if !targets.contains(&req.target) {
                targets.push(req.target.clone());
            }
        }
        targets
    }

    /// Returns the number of non-cancelled queued permissions targeting sessions other than the
    /// currently focused session.
    #[must_use]
    pub fn unfocused_pending_permission_count(&self) -> usize {
        self.unfocused_pending_permission_summary().0
    }

    /// Returns `(count, first_target)` for non-cancelled queued permissions targeting sessions
    /// other than the currently focused session in a single pass.
    #[must_use]
    pub fn unfocused_pending_permission_summary(&self) -> (usize, Option<&SessionTarget>) {
        let focused = self.sessions.focused();
        let mut count = 0;
        let mut first = None;
        for req in &self.permissions.queued {
            if req.is_cancelled() || req.target == *focused {
                continue;
            }
            if first.is_none() {
                first = Some(&req.target);
            }
            count += 1;
        }
        (count, first)
    }

    /// Denies and clears all active and queued permission requests across all sessions.
    pub fn cancel_pending_permissions(&mut self) {
        if let Some((_, active)) = self.permissions.active.take() {
            active.respond(PermissionDecision::Deny);
        }
        while let Some(queued) = self.permissions.queued.pop_front() {
            queued.respond(PermissionDecision::Deny);
        }
        self.clear_permission_overlay();
    }

    /// Denies and clears all active and queued permission requests targeting `target`.
    pub fn cancel_pending_permissions_for(&mut self, target: &SessionTarget) {
        if self
            .permissions
            .active
            .as_ref()
            .is_some_and(|(_, active)| active.target == *target)
            && let Some((_, active)) = self.permissions.active.take()
        {
            active.respond(PermissionDecision::Deny);
            self.clear_permission_overlay();
        }
        let mut idx = 0;
        while idx < self.permissions.queued.len() {
            if self.permissions.queued[idx].target == *target {
                if let Some(queued) = self.permissions.queued.remove(idx) {
                    queued.respond(PermissionDecision::Deny);
                }
            } else {
                idx += 1;
            }
        }
    }

    /// Dismisses any active or queued permission request matching `request_id` (used when another
    /// attached daemon client wins permission arbitration and the server sends `$/cancel_request`).
    ///
    /// Returns `true` if a matching permission prompt was dismissed.
    pub fn dismiss_permission_by_request_id(&mut self, request_id: &str) -> bool {
        if self
            .permissions
            .active
            .as_ref()
            .is_some_and(|(_, active)| active.request_id.as_deref() == Some(request_id))
        {
            _ = self.permissions.active.take();
            self.clear_permission_overlay();
            self.promote_next_permission();
            return true;
        }
        let before = self.permissions.queued.len();
        self.permissions
            .queued
            .retain(|req| req.request_id.as_deref() != Some(request_id));
        self.permissions.queued.len() != before
    }

    pub(super) fn park_active_permission_for_focus_switch(&mut self) {
        if let Some((_, active)) = self.permissions.active.take() {
            if !active.is_cancelled() {
                self.permissions.queued.push_front(active);
            }
            self.clear_permission_overlay();
        }
    }

    pub(super) fn resolve_active_permission_at(
        &mut self,
        decision: PermissionDecision,
        scope: PermissionDecisionScope,
        now: Instant,
    ) {
        if let Some((_, active)) = self.permissions.active.take() {
            debug_assert_eq!(&active.target, self.sessions.focused());
            if scope == PermissionDecisionScope::Session
                && active.cache_target.is_cacheable()
                && let Some(cache) = self.permission_cache_for(&active.target)
            {
                _ = cache.record(&active.as_permission_request(), decision);
            }
            active.respond_with_scope(decision, scope);
        }
        self.promote_next_permission_at(now);
    }

    pub(super) fn promote_next_permission(&mut self) {
        let now = self.task_clock_now();
        self.promote_next_permission_at(now);
    }

    pub(super) fn promote_next_permission_at(&mut self, now: Instant) {
        let mut idx = 0;
        while idx < self.permissions.queued.len() {
            if self.permissions.queued[idx].is_cancelled() {
                _ = self.permissions.queued.remove(idx);
                continue;
            }
            if self.permissions.queued[idx].target != *self.sessions.focused() {
                idx += 1;
                continue;
            }
            if self.permissions.queued[idx].cache_target.is_cacheable()
                && let Some(decision) = self
                    .sessions
                    .active()
                    .permission_cache
                    .lookup(&self.permissions.queued[idx].as_permission_request())
            {
                if let Some(next) = self.permissions.queued.remove(idx) {
                    next.respond(decision);
                }
                continue;
            }
            if let Some(next) = self.permissions.queued.remove(idx) {
                self.activate_permission_request_at(next, now);
            }
            return;
        }
    }

    fn permission_cache_for(&self, target: &SessionTarget) -> Option<&SessionPermissionCache> {
        self.sessions
            .get(target)
            .map(|session| session.permission_cache.as_ref())
    }

    fn activate_permission_request_at(&mut self, request: PendingPermissionRequest, now: Instant) {
        let id = self.permissions.next_id;
        self.permissions.next_id = self.permissions.next_id.wrapping_add(1);
        let overlay = if request.tool_name == EXIT_PLAN_MODE_TOOL_NAME {
            let message = format_exit_plan_mode_prompt(&request);
            Overlay::confirm("Exit Plan Mode", message)
                .with_default(false)
                .with_labels("[y] Exit Plan", "[n] Stay in Plan")
        } else {
            let (message, arguments) = format_permission_prompt(&request);
            Overlay::permission(
                "Permission Required",
                message,
                request.cache_target.is_cacheable(),
                request.cache_target.display_summary(),
            )
            .with_arguments(arguments)
        };
        let guard_until = self
            .active_session_mut()
            .activity
            .take_recent_typing(now, PERMISSION_TYPING_RECENCY)
            .then_some(now + PERMISSION_GUARD_WINDOW);
        self.permissions.active = Some((id, request));
        self.open_overlay_with_kind(overlay, OverlayKind::PermissionConfirm { guard_until });
    }

    fn clear_permission_overlay(&mut self) {
        if matches!(
            self.overlay,
            Some(ActiveOverlay {
                kind: OverlayKind::PermissionConfirm { .. },
                ..
            })
        ) {
            self.cancel_mouse_gesture();
            self.overlay = None;
        }
    }

    pub(super) fn close_fullscreen(&mut self) {
        match self.fullscreen {
            Some(FullscreenMode::TaskPreview(_)) => self.close_task_preview(),
            Some(FullscreenMode::EntryViewer(_)) => {
                if let Some(FullscreenMode::EntryViewer(state)) = self.take_fullscreen() {
                    self.last_click = None;
                    if matches!(
                        state.return_to.as_deref(),
                        Some(FullscreenMode::TaskPreview(_))
                    ) {
                        self.tasks.clear_preview_caches();
                        self.clear_copied_code_block_for(super::CodeBlockSurface::TaskPreview);
                    }
                }
            }
            Some(
                FullscreenMode::Rewind(_)
                | FullscreenMode::Resume(_)
                | FullscreenMode::PluginView(_),
            ) => {
                _ = self.take_fullscreen();
                self.last_click = None;
            }
            None => {}
        }
    }

    /// Refreshes any open snapshot-backed overlay in place after live session state updates.
    pub(super) fn sync_live_overlay(&mut self) {
        let Some(active) = self.overlay.as_ref() else {
            return;
        };
        if matches!(active.kind, OverlayKind::ContextBreakdown) {
            let updated_body = format_context_breakdown_markdown(&self.session_context_snapshot());
            if let Some(ActiveOverlay {
                overlay: Overlay::Info { body, .. },
                ..
            }) = self.overlay.as_mut()
            {
                *body = updated_body;
            }
        }
    }

    fn format_mode_picker_details(&self) -> Vec<String> {
        let status_line = if matches!(self.plugin_load_kind(), Some(PluginLoadKind::Startup)) {
            "Auto: checking permission classifiers (plugins loading...)".to_owned()
        } else if self.active_session().meta.has_permission_classifier {
            self.format_active_classifier_status()
        } else {
            self.format_unavailable_classifier_status()
        };
        let prefix = self.command_prefix();
        vec![
            status_line,
            format!("Run {prefix}doctor to inspect active hooks and guard rules."),
        ]
    }

    fn format_active_classifier_status(&self) -> String {
        let mut active_names = Vec::new();
        for client in self.plugins() {
            let manifest = client.manifest();
            if self.is_client_unavailable(client) || !manifest.capabilities.permission_classifier {
                continue;
            }
            if let Some(service) = manifest.services.iter().find(|service| {
                matches!(
                    service.state,
                    PluginServiceState::Degraded | PluginServiceState::Failed
                )
            }) {
                let summary = service
                    .summary
                    .as_deref()
                    .or(service.error.as_deref())
                    .and_then(first_line_compact)
                    .unwrap_or_else(|| {
                        if service.name.trim().is_empty() {
                            match service.state {
                                PluginServiceState::Failed => "failed".to_owned(),
                                _ => "degraded".to_owned(),
                            }
                        } else {
                            service.name.clone()
                        }
                    });
                let plugin_name = &manifest.name;
                return format!("Auto: degraded ({plugin_name}: {summary}).");
            }
            active_names.push(manifest.name.clone());
        }

        if !active_names.is_empty() {
            let names = active_names.join(", ");
            return format!("Auto: ready via {names}");
        }
        "Auto: permission classifier active".to_owned()
    }

    fn format_unavailable_classifier_status(&self) -> String {
        let failed = self
            .plugins()
            .iter()
            .find_map(|client| {
                let manifest = client.manifest();
                (self.is_client_unavailable(client)
                    && (manifest.capabilities.permission_classifier
                        || is_classifier_plugin_name(&manifest.name)))
                .then(|| {
                    let reason = self.plugin_unavailable_reason(client).map(Cow::into_owned);
                    (manifest.name.clone(), reason)
                })
            })
            .or_else(|| {
                self.unavailable_plugins()
                    .iter()
                    .find(|(name, _)| is_classifier_plugin_name(name))
                    .map(|(name, reason)| (name.clone(), reason.clone()))
            });

        if let Some((plugin_name, raw_reason)) = failed {
            let reason = raw_reason
                .as_deref()
                .and_then(first_line_compact)
                .unwrap_or_else(|| "unavailable".to_owned());
            let prefix = self.command_prefix();
            return format!(
                "Auto unavailable: {plugin_name} failed ({reason}). Run {prefix}plugin reload or {prefix}doctor."
            );
        }

        "Auto unavailable: no permission classifier active (enable [guard.auto_classifier] or a classifier plugin)".to_owned()
    }
}

fn is_classifier_plugin_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("guard") || lower.contains("classifier")
}

fn is_continued_typing_key(key: KeyEvent, overlay: &Overlay, keymap: &Keymap) -> bool {
    if let Some(ch) = plain_char(key) {
        return !overlay.is_decision_char(ch);
    }
    keymap.resolve(&key).is_some_and(CommandId::is_text_edit)
        || is_text_cursor_edit_key(key)
        || matches!(
            (key.code, key.modifiers),
            (KeyCode::Backspace | KeyCode::Delete, KeyModifiers::SHIFT)
        )
}

fn format_exit_plan_mode_prompt(request: &PendingPermissionRequest) -> String {
    let mut message = request
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .unwrap_or("Exit Plan mode and enable mutating tools?")
        .to_owned();
    if let Some(summary) = request
        .arguments
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        message.push_str("\n\nPlan summary: ");
        message.push_str(summary);
    }
    message
}

const PERMISSION_ARG_PRIMARY_KEYS: &[&str] =
    &["command", "path", "file_path", "pattern", "url", "query"];

fn format_permission_prompt(request: &PendingPermissionRequest) -> (String, Option<String>) {
    let mut message = format!("Allow tool `{}` to run?", request.tool_name);
    if let Some(reason) = request.reason.as_deref().filter(|r| !r.trim().is_empty()) {
        message.push_str("\n\n");
        message.push_str(reason.trim());
    }
    let arguments = format_permission_arguments(&request.arguments);
    (message, arguments)
}

pub(super) fn format_permission_arguments(args: &Value) -> Option<String> {
    match args {
        Value::Null => None,
        Value::Object(map) => {
            let mut entries: Vec<(&str, &Value)> = map
                .iter()
                .filter(|(_, val)| !is_empty_permission_arg(val))
                .map(|(k, v)| (k.as_str(), v))
                .collect();
            if entries.is_empty() {
                return None;
            }
            entries.sort_by_key(|(key, _)| {
                let rank = PERMISSION_ARG_PRIMARY_KEYS
                    .iter()
                    .position(|&primary| primary == *key)
                    .unwrap_or(PERMISSION_ARG_PRIMARY_KEYS.len());
                (rank, *key)
            });
            let lines: Vec<String> = entries
                .into_iter()
                .map(|(key, val)| {
                    let formatted = match val {
                        Value::String(s) => Cow::Borrowed(s.as_str()),
                        Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_) => {
                            Cow::Owned(val.to_string())
                        }
                        Value::Null => Cow::Borrowed(""),
                    };
                    format!("{key}: {formatted}")
                })
                .collect();
            Some(lines.join("\n"))
        }
        other => Some(other.to_string()),
    }
}

fn is_empty_permission_arg(val: &Value) -> bool {
    match val {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        Value::Array(arr) => arr.is_empty(),
        Value::Object(map) => map.is_empty(),
        Value::Bool(_) | Value::Number(_) => false,
    }
}
