//! Slash-command dispatch, effect execution, and command picker overlays for [`App`].

use std::path::Path;

use ox_core::client::{ReasoningEffort, format_reasoning_effort_unsupported};
use ox_core::config::{MODEL_SWITCHING_UNAVAILABLE_MESSAGE, format_max_parallel_tool_calls};
use ox_core::context::format_context_breakdown_markdown;
use ox_core::message::ContentBlock;
use ox_core::permissions::SessionMode;
use ox_core::session::SessionError;

use crate::app::{
    ARCHIVED_ANCESTOR_UNARCHIVE_WARN, AUTH_LOGIN_NOTICE_KEY, App, AppAction,
    BUSY_COMMAND_NOTICE_KEY, CodeBlockSurface, DockSlot, EFFORT_SWITCH_NOTICE_KEY,
    MODEL_NOTICE_TTL, MODEL_SWITCH_NOTICE_KEY, NormalFocus, OverlayKind,
    PROFILE_SWITCH_BUSY_MESSAGE, PROFILE_SWITCH_DAEMON_UNAVAILABLE_MESSAGE,
    PROFILE_SWITCH_NOTICE_KEY, PROFILE_SWITCH_UNAVAILABLE_MESSAGE, PaneKind,
    SESSION_ARCHIVE_NOTICE_KEY, with_session_store,
};
use crate::input::command::{
    CommandContext, CommandEffect, ConcurrencyCmd, DiffPaneCmd, HistoryCmd, LayoutCmd,
    LayoutToggleTarget, LocalEffect, MouseCaptureCmd, PluginCmd, SideChatCmd,
};
use crate::input::keymap::CommandId;
use crate::input::overlay::Overlay;
use crate::notices::{Notice, NoticeSeverity};
use crate::render::markdown::CodeBlockSnippet;
use crate::render::wrapping::truncate_to_width;

const CODE_PREVIEW_MAX_WIDTH: usize = 50;

/// Maximum recursive `PluginCommandOutputMode::Command` dispatch depth allowed from a plugin
/// command result.
pub(crate) const MAX_PLUGIN_COMMAND_RECURSION_DEPTH: u8 = 1;

/// Returns `true` when `action` is in the explicit allowlist of safe keymap actions that a plugin
/// may trigger via `PluginCommandOutputMode::Action`.
#[must_use]
pub(crate) const fn is_plugin_allowed_action(action: CommandId) -> bool {
    matches!(
        action,
        CommandId::ToggleExpand
            | CommandId::ToggleFocus
            | CommandId::ScrollUp
            | CommandId::ScrollDown
            | CommandId::PageUp
            | CommandId::PageDown
            | CommandId::ClearScreen
            | CommandId::ToggleSideChat
            | CommandId::ToggleDiffPane
            | CommandId::ToggleMouseCapture
            | CommandId::SelectModel
            | CommandId::CycleEffort
            | CommandId::CycleSessionMode
            | CommandId::OpenRewind
            | CommandId::OpenEditor
            | CommandId::ReverseSearch
            | CommandId::DismissOverlay
    )
}

impl App {
    pub(in crate::app) fn dispatch_command(&self, input: &str) -> Option<CommandEffect> {
        let ctx = self.command_context();
        self.commands.dispatch(input, &ctx)
    }

    pub(crate) fn dispatch_plugin_output_command(
        &mut self,
        raw: &str,
    ) -> Result<Option<AppAction>, String> {
        let trimmed = raw.trim();
        let Some(rest) = trimmed.strip_prefix('/') else {
            return Err(
                "Plugin command output with mode `command` must start with `/`.".to_owned(),
            );
        };
        if rest.trim().is_empty() {
            return Err(
                "Plugin command output with mode `command` must name a command.".to_owned(),
            );
        }
        let prefixed = format!("{}{rest}", self.command_prefix());
        let effect = self.dispatch_command(&prefixed);
        Ok(effect.and_then(|eff| self.apply_command_effect(eff)))
    }

    pub(crate) fn dispatch_plugin_output_action(
        &mut self,
        raw: &str,
    ) -> Result<Option<AppAction>, String> {
        let trimmed = raw.trim();
        let Some(action) = CommandId::from_name(trimmed) else {
            return Err(format!("Unknown keymap action `{trimmed}`."));
        };
        if !is_plugin_allowed_action(action) {
            return Err(format!(
                "Keymap action `{trimmed}` is not permitted from plugin output."
            ));
        }
        let now = self.task_clock_now();
        Ok(self.execute_command_id(action, None, now))
    }

    pub(crate) fn enqueue_pending_action(&mut self, action: AppAction) {
        self.pending_actions.push_back(action);
    }

    pub(super) fn command_context(&self) -> CommandContext<'_> {
        let now_secs = u64::try_from(self.wall_clock_now_ms() / 1_000).unwrap_or(0);
        let session = self.active_session();
        CommandContext {
            entries: &session.transcript.entries,
            model: self.model_display_name(),
            session_id: session.meta.session_id.as_deref(),
            cwd: session.meta.cwd.as_deref().map(Path::new),
            now_secs,
            command_prefix: self.command_prefix(),
        }
    }

    pub(in crate::app) fn apply_command_effect(
        &mut self,
        effect: CommandEffect,
    ) -> Option<AppAction> {
        if self.is_focused_on_subagent() && !is_subagent_allowed_command_effect(&effect) {
            if matches!(
                &effect,
                CommandEffect::InvokePluginCommand { command, .. } if command == "palette"
            ) {
                self.open_palette();
                return None;
            }
            self.notify_root_only_action();
            return None;
        }
        match effect {
            CommandEffect::Local(local) => {
                self.apply_local_command_effect(local);
                None
            }

            CommandEffect::Quit => self.request_quit(),

            CommandEffect::Detach => Some(AppAction::DetachSession),

            CommandEffect::ArchiveSession => self.guard_writable_idle(
                "Cannot archive session while the agent is busy.",
                AppAction::ArchiveSession,
            ),

            CommandEffect::ClearTranscript => self.guard_writable_idle(
                "Cannot clear transcript while the agent is busy.",
                AppAction::Clear,
            ),

            CommandEffect::ClearScreen(keep_turns) => {
                self.clear_screen(keep_turns);
                Some(AppAction::ClearScreen)
            }

            CommandEffect::ListPeers => Some(AppAction::ListPeers),

            CommandEffect::OpenResume(session_id) => self.apply_resume_command(session_id),

            CommandEffect::SubmitPrompt {
                text,
                context_tags,
                display_text,
            } => self.guard_writable_idle(
                "Cannot submit prompt while the agent is busy.",
                AppAction::Submit {
                    content: vec![ContentBlock::text(text)],
                    context_tags,
                    display_content: display_text.map(|text| vec![ContentBlock::text(text)]),
                },
            ),

            CommandEffect::AskSideQuestion(question) => Some(AppAction::AskSideQuestion(question)),

            CommandEffect::Fork(turn_index) => self.guard_writable_idle(
                "Cannot fork session while the agent is busy.",
                AppAction::Fork {
                    turn_index,
                    prefill: None,
                },
            ),

            CommandEffect::SideChat(cmd) => self.apply_side_chat_command(cmd),

            CommandEffect::DiffPane(cmd) => self.apply_diff_pane_command(cmd),

            CommandEffect::Layout(cmd) => self.apply_layout_command(cmd),

            CommandEffect::MouseCapture(cmd) => Some(self.apply_mouse_capture_command(cmd)),

            CommandEffect::OpenDoctor => Some(self.open_doctor_overlay()),

            CommandEffect::Login {
                provider,
                device,
                no_browser,
            } => self.guard_writable(|this| this.apply_login_command(provider, device, no_browser)),

            CommandEffect::Plugin(cmd) => self.apply_plugin_command(cmd),

            CommandEffect::Compact(focus) => {
                self.guard_writable(|this| this.apply_compact_command(focus))
            }

            CommandEffect::Recap => self.apply_recap_command(),

            CommandEffect::Model(target) => {
                self.guard_writable(|this| this.apply_model_command(target))
            }

            CommandEffect::Profile(target) => {
                self.guard_writable(|this| this.apply_profile_command(target))
            }

            CommandEffect::Theme(target) => self.apply_theme_command(target),

            CommandEffect::Effort(level) => {
                self.guard_writable(|this| this.apply_effort_command(level))
            }

            CommandEffect::Concurrency(cmd) => self.apply_concurrency_command(cmd),

            CommandEffect::SetSessionMode(mode) => {
                self.guard_writable(|this| this.request_session_mode(mode))
            }

            CommandEffect::CopyToClipboard(text) => Some(AppAction::CopyToClipboard(text)),

            CommandEffect::WriteFile { path, content } => {
                Some(AppAction::WriteFile { path, content })
            }

            CommandEffect::InvokePluginCommand {
                plugin,
                command,
                args,
            } => Some(AppAction::InvokePluginCommand {
                plugin,
                command,
                args,
            }),
        }
    }

    fn apply_local_command_effect(&mut self, effect: LocalEffect) {
        match effect {
            LocalEffect::UnarchiveSession => {
                if !self.guard_read_only_command() {
                    self.unarchive_current_session();
                }
            }
            LocalEffect::OpenPalette => self.open_palette(),
            LocalEffect::History(cmd) => self.apply_history_command(cmd),
            LocalEffect::OpenRewind { prefill } => self.open_rewind_picker(prefill),
            LocalEffect::SystemMessage(msg) => self.push_system_message(msg),
            LocalEffect::OpenHelp(query) => self.open_help_overlay(query.as_deref()),
            LocalEffect::OpenOverlay(overlay) => self.open_overlay(overlay),
            LocalEffect::OpenContext => self.open_context_overlay(),
            LocalEffect::OpenModePicker => self.open_mode_picker(),
            LocalEffect::OpenCodeBlockPicker(blocks) => self.open_code_block_picker(blocks),
        }
    }

    fn unarchive_current_session(&mut self) {
        enum UnarchiveOutcome {
            Unarchived,
            AlreadyActive,
            Missing,
            BlockedByAncestor,
        }

        if self.is_busy() {
            self.push_notice(
                BUSY_COMMAND_NOTICE_KEY,
                NoticeSeverity::Warn,
                "Cannot unarchive session while the agent is busy.",
            );
            return;
        }
        let (Some(store), Some(session_id)) = (
            self.session_store().cloned(),
            self.active_session()
                .meta
                .session_id
                .as_deref()
                .map(str::to_owned),
        ) else {
            self.push_notice(
                SESSION_ARCHIVE_NOTICE_KEY,
                NoticeSeverity::Warn,
                "No persisted session to unarchive.",
            );
            return;
        };

        let result = with_session_store(&store, |s| {
            let Some(record) = s.get_session(&session_id)? else {
                return Ok::<_, SessionError>(UnarchiveOutcome::Missing);
            };
            if record.archived_at.is_none() {
                return if s.archived_ancestor_id(&session_id)?.is_some() {
                    Ok(UnarchiveOutcome::BlockedByAncestor)
                } else {
                    Ok(UnarchiveOutcome::AlreadyActive)
                };
            }
            match s.unarchive_session(&session_id) {
                Ok(()) => Ok(UnarchiveOutcome::Unarchived),
                Err(SessionError::ArchivedAncestor { .. }) => {
                    Ok(UnarchiveOutcome::BlockedByAncestor)
                }
                Err(err) => Err(err),
            }
        });

        match result {
            Ok(UnarchiveOutcome::Unarchived) => self.push_notice(
                SESSION_ARCHIVE_NOTICE_KEY,
                NoticeSeverity::Info,
                "Unarchived current session.",
            ),
            Ok(UnarchiveOutcome::AlreadyActive) => self.push_notice(
                SESSION_ARCHIVE_NOTICE_KEY,
                NoticeSeverity::Info,
                "Current session is already active.",
            ),
            Ok(UnarchiveOutcome::Missing) => self.push_notice(
                SESSION_ARCHIVE_NOTICE_KEY,
                NoticeSeverity::Warn,
                "No persisted session to unarchive.",
            ),
            Ok(UnarchiveOutcome::BlockedByAncestor) => self.push_notice(
                SESSION_ARCHIVE_NOTICE_KEY,
                NoticeSeverity::Warn,
                ARCHIVED_ANCESTOR_UNARCHIVE_WARN,
            ),
            Err(err) => self.push_notice(
                SESSION_ARCHIVE_NOTICE_KEY,
                NoticeSeverity::Error,
                format!("Failed to unarchive session: {err}"),
            ),
        }
    }

    fn apply_history_command(&mut self, cmd: HistoryCmd) {
        match cmd {
            HistoryCmd::Search => {
                self.open_reverse_search();
                if self.overlay().is_none() {
                    self.push_system_message("Prompt history is empty.");
                }
            }
            HistoryCmd::ClearProject => {
                let cwd = self.normalized_cwd();
                self.sessions.active_mut().composer.history.clear();
                if let (Some(store), Some(cwd)) = (self.env.history_store.as_mut(), cwd.as_deref())
                {
                    store.clear_project(cwd);
                }
                self.push_system_message("Cleared prompt history for this project.");
            }
            HistoryCmd::ClearAll => {
                self.sessions.active_mut().composer.history.clear();
                if let Some(store) = self.env.history_store.as_mut() {
                    store.clear_all();
                }
                self.push_system_message("Cleared prompt history for all projects.");
            }
        }
    }

    fn open_context_overlay(&mut self) {
        let body = format_context_breakdown_markdown(&self.session_context_snapshot());
        self.open_overlay_with_kind(
            Overlay::info("Context Breakdown", body, false),
            OverlayKind::ContextBreakdown,
        );
    }

    fn open_code_block_picker(&mut self, blocks: Vec<CodeBlockSnippet>) {
        let ascii = self.tui_config.glyphs.is_ascii();
        let items: Vec<String> = blocks
            .iter()
            .enumerate()
            .map(|(idx, block)| format_code_block_picker_item(idx + 1, block, ascii))
            .collect();
        self.open_overlay_with_kind(
            Overlay::select("Copy code block", items),
            OverlayKind::CopyCodeBlock { blocks },
        );
    }

    fn guard_writable(
        &mut self,
        run: impl FnOnce(&mut Self) -> Option<AppAction>,
    ) -> Option<AppAction> {
        if self.guard_read_only_command() {
            None
        } else {
            run(self)
        }
    }

    fn guard_writable_idle(&mut self, busy_message: &str, action: AppAction) -> Option<AppAction> {
        self.guard_writable(|this| this.guard_idle(busy_message, action))
    }

    pub(in crate::app) fn guard_read_only_command(&mut self) -> bool {
        if self.active_session().is_read_only() {
            self.push_notice(
                BUSY_COMMAND_NOTICE_KEY,
                NoticeSeverity::Warn,
                "Session is attached in read-only observer mode.",
            );
            true
        } else {
            false
        }
    }

    fn guard_idle(&mut self, busy_message: &str, action: AppAction) -> Option<AppAction> {
        if self.is_busy() {
            self.push_notice(BUSY_COMMAND_NOTICE_KEY, NoticeSeverity::Warn, busy_message);
            None
        } else {
            Some(action)
        }
    }

    pub(crate) fn clear_transcript(&mut self) {
        self.clear_pending_compact();
        let session = self.active_session_mut();
        session.transcript.clear();
        session.reset_composer_attachment_counters();
        session.usage.reset_context();
        session.usage.session_cost_micros = None;
        self.clear_copied_code_block_for(CodeBlockSurface::Transcript);
    }

    fn apply_resume_command(&mut self, session_id: Option<String>) -> Option<AppAction> {
        if let Some(id) = session_id {
            self.guard_idle(
                "Cannot resume session while the agent is busy.",
                AppAction::SwitchSession(id),
            )
        } else {
            self.open_resume_from_store();
            None
        }
    }

    fn apply_side_chat_command(&mut self, cmd: SideChatCmd) -> Option<AppAction> {
        match cmd {
            SideChatCmd::Open(None) => {
                if self.focus_side_chat() {
                    None
                } else {
                    Some(AppAction::OpenSideChat {
                        topic: None,
                        session_id: None,
                    })
                }
            }
            SideChatCmd::Open(Some(topic)) => Some(AppAction::OpenSideChat {
                topic: Some(topic),
                session_id: None,
            }),
            SideChatCmd::List => Some(AppAction::ListSideChats),
            SideChatCmd::Close => {
                let session_id = self.close_side_chat();
                Some(AppAction::CloseSideChat { session_id })
            }
        }
    }

    fn apply_diff_pane_command(&mut self, cmd: DiffPaneCmd) -> Option<AppAction> {
        match cmd {
            DiffPaneCmd::Toggle => self.toggle_diff_pane(),
            DiffPaneCmd::Close => {
                self.close_diff_pane();
                None
            }
            DiffPaneCmd::Refresh => {
                if self.is_diff_pane_open() {
                    Some(self.request_diff_refresh(true))
                } else {
                    Some(self.open_diff_pane(true))
                }
            }
        }
    }

    fn apply_layout_command(&mut self, cmd: LayoutCmd) -> Option<AppAction> {
        match cmd {
            LayoutCmd::Show => {
                let mut lines = Vec::with_capacity(DockSlot::ALL.len());
                for slot in DockSlot::ALL {
                    let s = self.dock.slot(slot);
                    let pct = s.ratio_percent();
                    let state = if s.open { "open" } else { "closed" };
                    let tabs = if s.tabs.is_empty() {
                        "none".to_owned()
                    } else {
                        s.tabs
                            .iter()
                            .map(|&pane| {
                                let name = pane.as_str();
                                if s.active == Some(pane) {
                                    format!("[{name}]")
                                } else {
                                    name.to_owned()
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    let slot_name = slot.as_str();
                    lines.push(format!("{slot_name}: {state} ({pct}%, tabs: {tabs})"));
                }
                let summary = lines.join(" | ");
                self.push_system_message(format!("Layout: {summary}"));
                None
            }
            LayoutCmd::Reset => {
                self.reset_dock_layout();
                self.push_notice("layout", NoticeSeverity::Info, "Layout reset to defaults.");
                None
            }
            LayoutCmd::Dock { pane, slot } => {
                self.dock.move_pane(pane, slot);
                self.set_normal_focus(NormalFocus::Dock(slot));
                self.flush_ui_state();
                match pane {
                    PaneKind::Diff if self.diff_pane.snapshot.is_none() => {
                        Some(self.request_diff_refresh(false))
                    }
                    PaneKind::SideChat if self.side_chat.is_none() => {
                        Some(AppAction::OpenSideChat {
                            topic: None,
                            session_id: None,
                        })
                    }
                    PaneKind::Agents | PaneKind::Diff | PaneKind::SideChat => None,
                }
            }
            LayoutCmd::Toggle(LayoutToggleTarget::Slot(slot)) => {
                let fallback = [PaneKind::Agents, PaneKind::Diff]
                    .into_iter()
                    .find(|pane| pane.default_slot(&self.tui_config.layout) == slot);
                let opened = self.dock.toggle_slot(slot, fallback);
                if !opened && self.normal_focus == NormalFocus::Dock(slot) {
                    self.set_normal_focus(NormalFocus::Primary);
                }
                self.flush_ui_state();
                if opened {
                    match self.dock.slot(slot).active {
                        Some(PaneKind::Diff) if self.diff_pane.snapshot.is_none() => {
                            Some(self.request_diff_refresh(false))
                        }
                        Some(PaneKind::SideChat) if self.side_chat.is_none() => {
                            Some(AppAction::OpenSideChat {
                                topic: None,
                                session_id: None,
                            })
                        }
                        _ => None,
                    }
                } else {
                    None
                }
            }
            LayoutCmd::Toggle(LayoutToggleTarget::Pane(pane)) => match pane {
                PaneKind::Agents => {
                    self.toggle_agents_pane();
                    None
                }
                PaneKind::SideChat => self.toggle_side_chat(),
                PaneKind::Diff => self.toggle_diff_pane(),
            },
            LayoutCmd::Size { slot, percent } => {
                let target_ratio = f32::from(percent) / 100.0;
                _ = self.dock.set_ratio(slot, target_ratio);
                let effective_pct = self.dock.slot(slot).ratio_percent();
                let slot_label = slot.label();
                self.flush_ui_state();
                self.push_notice(
                    "layout",
                    NoticeSeverity::Info,
                    format!("{slot_label} dock resized to {effective_pct}%."),
                );
                None
            }
        }
    }

    fn apply_mouse_capture_command(&self, cmd: MouseCaptureCmd) -> AppAction {
        AppAction::SetMouseCapture(match cmd {
            MouseCaptureCmd::Toggle => !self.mouse_capture(),
            MouseCaptureCmd::Enable => true,
            MouseCaptureCmd::Disable => false,
        })
    }

    fn apply_login_command(
        &mut self,
        provider: Option<String>,
        device: bool,
        no_browser: bool,
    ) -> Option<AppAction> {
        if self.is_auth_logging_in() {
            self.push_notice(
                AUTH_LOGIN_NOTICE_KEY,
                NoticeSeverity::Warn,
                "Provider login is already in progress. Press Esc to cancel.",
            );
            None
        } else {
            Some(AppAction::AuthLogin {
                provider,
                device,
                no_browser,
            })
        }
    }

    fn apply_plugin_command(&mut self, cmd: PluginCmd) -> Option<AppAction> {
        match cmd {
            PluginCmd::Status => {
                self.open_plugin_status_overlay();
                None
            }
            PluginCmd::Reload => self.guard_idle(
                "Cannot reload plugins while the agent is busy.",
                AppAction::ReloadPlugins,
            ),
        }
    }

    fn apply_compact_command(&mut self, focus: Option<String>) -> Option<AppAction> {
        if self.is_manual_compacting() {
            self.push_notice(
                BUSY_COMMAND_NOTICE_KEY,
                NoticeSeverity::Warn,
                "Compaction is already in progress.",
            );
            None
        } else if self.is_busy() {
            self.queue_pending_compact(focus);
            None
        } else {
            Some(AppAction::Compact(focus))
        }
    }

    fn apply_recap_command(&mut self) -> Option<AppAction> {
        if self.active_session().transcript.messages.is_empty() {
            self.push_system_message("Nothing to recap yet.");
            None
        } else {
            Some(AppAction::RequestRecap { manual: true })
        }
    }

    fn apply_model_command(&mut self, target: Option<String>) -> Option<AppAction> {
        if let Some(target) = target {
            Some(AppAction::SwitchModel(target))
        } else {
            self.open_model_picker();
            None
        }
    }

    pub(super) fn open_model_picker(&mut self) {
        if self.guard_read_only_command() {
            return;
        }
        if self.is_daemon_mode() {
            self.open_daemon_model_picker();
            return;
        }
        if let Some(resolver) = self.model_resolver() {
            self.open_local_model_picker(&resolver);
            return;
        }
        self.queue_model_warning(MODEL_SWITCH_NOTICE_KEY, MODEL_SWITCHING_UNAVAILABLE_MESSAGE);
    }

    fn open_daemon_model_picker(&mut self) {
        if self.daemon_model_options().is_empty() {
            let prefix = self.command_prefix();
            self.queue_model_warning(
                MODEL_SWITCH_NOTICE_KEY,
                format!("No models advertised by daemon (use {prefix}model <name>)"),
            );
            return;
        }

        let meta = &self.active_session().meta;
        let active_key = meta.active_model_key.as_deref();
        let active_wire_model = meta.model.as_str();
        let options = self.daemon_model_options();
        let mut items = Vec::with_capacity(options.len());
        let mut model_keys = Vec::with_capacity(options.len());
        let mut selected = 0;

        for (idx, option) in options.iter().enumerate() {
            let is_active = active_key == Some(option.value.as_str())
                || active_wire_model == option.value.as_str();
            if is_active {
                selected = idx;
            }
            let suffix = if is_active { " (active)" } else { "" };
            let name = &option.name;
            let detail = option
                .description
                .as_deref()
                .map(str::trim)
                .filter(|desc| !desc.is_empty() && *desc != name)
                .or_else(|| {
                    option
                        .display_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|display| !display.is_empty() && *display != name)
                });
            let label = match detail {
                Some(detail) => format!("{name} - {detail}{suffix}"),
                None => format!("{name}{suffix}"),
            };
            items.push(label);
            model_keys.push(option.value.clone());
        }

        self.open_overlay_with_kind(
            Overlay::select("Switch model", items).with_selected(selected),
            OverlayKind::ModelPicker { model_keys },
        );
    }

    fn open_local_model_picker(&mut self, resolver: &ox_core::subagent::ConfigModelResolver) {
        let models = resolver.models();
        if models.is_empty() {
            let prefix = self.command_prefix();
            self.queue_model_warning(
                MODEL_SWITCH_NOTICE_KEY,
                format!("No configured models in config.toml (use {prefix}model <name>)"),
            );
            return;
        }

        let meta = &self.active_session().meta;
        let active_key = meta.active_model_key.as_deref();
        let active_wire_model = meta.model.as_str();
        let mut items = Vec::with_capacity(models.len());
        let mut model_keys = Vec::with_capacity(models.len());
        let mut selected = 0;

        let catalog = resolver.catalog();
        for (idx, (key, cfg)) in models.iter().enumerate() {
            let is_active = match active_key {
                Some(active) => active == key,
                None => cfg.model == active_wire_model,
            };
            if is_active {
                selected = idx;
            }
            let suffix = if is_active { " (active)" } else { "" };
            let label = match catalog.describe_model_option(key, cfg).description {
                Some(desc) => format!("{key} - {desc}{suffix}"),
                None => format!("{key}{suffix}"),
            };
            items.push(label);
            model_keys.push(key.clone());
        }

        self.open_overlay_with_kind(
            Overlay::select("Switch model", items).with_selected(selected),
            OverlayKind::ModelPicker { model_keys },
        );
    }

    fn apply_profile_command(&mut self, target: Option<String>) -> Option<AppAction> {
        if self.is_busy() {
            self.queue_model_warning(PROFILE_SWITCH_NOTICE_KEY, PROFILE_SWITCH_BUSY_MESSAGE);
            return None;
        }
        if let Some(raw) = target {
            if raw.eq_ignore_ascii_case("none") {
                Some(AppAction::SwitchProfile(None))
            } else {
                Some(AppAction::SwitchProfile(Some(raw)))
            }
        } else {
            self.open_profile_picker();
            None
        }
    }

    fn open_profile_picker(&mut self) {
        if self.is_daemon_mode() {
            self.queue_model_warning(
                PROFILE_SWITCH_NOTICE_KEY,
                PROFILE_SWITCH_DAEMON_UNAVAILABLE_MESSAGE,
            );
            return;
        }
        let Some(resolver) = self.model_resolver() else {
            self.queue_model_warning(
                PROFILE_SWITCH_NOTICE_KEY,
                PROFILE_SWITCH_UNAVAILABLE_MESSAGE,
            );
            return;
        };
        let profiles = resolver.profiles();
        let active_profile = self.active_profile();
        if profiles.is_empty() && active_profile.is_none() {
            self.queue_model_warning(PROFILE_SWITCH_NOTICE_KEY, "No profiles configured");
            return;
        }

        let mut items = Vec::with_capacity(profiles.len() + 1);
        let mut profile_names = Vec::with_capacity(profiles.len() + 1);
        let mut selected = 0;

        let none_suffix = if active_profile.is_none() {
            " (active)"
        } else {
            ""
        };
        items.push(format!("none - base config{none_suffix}"));
        profile_names.push(None);

        for (name, profile) in profiles {
            let is_active = active_profile == Some(name.as_str());
            if is_active {
                selected = items.len();
            }
            let suffix = if is_active { " (active)" } else { "" };
            let label = match profile.description.as_deref() {
                Some(desc) => format!("{name} - {desc}{suffix}"),
                None => format!("{name}{suffix}"),
            };
            items.push(label);
            profile_names.push(Some(name.clone()));
        }

        self.open_overlay_with_kind(
            Overlay::select("Switch profile", items).with_selected(selected),
            OverlayKind::ProfilePicker { profile_names },
        );
    }

    fn apply_effort_command(&mut self, level: Option<ReasoningEffort>) -> Option<AppAction> {
        if let Some(level) = level {
            Some(AppAction::SetReasoningEffort(level))
        } else {
            self.open_effort_picker();
            None
        }
    }

    fn open_effort_picker(&mut self) {
        let Some(levels) = self.supported_efforts_or_warn() else {
            return;
        };

        let current = self.active_session().meta.reasoning_effort;
        let selected = current
            .and_then(|effort| levels.iter().position(|&item| item == effort))
            .unwrap_or(0);
        let items: Vec<String> = levels
            .iter()
            .map(|&level| {
                if current == Some(level) {
                    format!("{level} (active)")
                } else {
                    level.to_string()
                }
            })
            .collect();

        self.open_overlay_with_kind(
            Overlay::select("Reasoning effort", items).with_selected(selected),
            OverlayKind::EffortPicker { levels },
        );
    }

    pub(super) fn cycle_reasoning_effort(&mut self) -> Option<AppAction> {
        if self.guard_read_only_command() {
            return None;
        }
        let levels = self.supported_efforts_or_warn()?;
        let next = match self.active_session().meta.reasoning_effort {
            Some(current) => match levels.iter().position(|&level| level == current) {
                Some(idx) => levels[(idx + 1) % levels.len()],
                None => levels[0],
            },
            None => levels[0],
        };
        Some(AppAction::SetReasoningEffort(next))
    }

    fn supported_efforts_or_warn(&mut self) -> Option<Vec<ReasoningEffort>> {
        let meta = &self.active_session().meta;
        let entry = match &self.model_resolver {
            Some(slot) => slot
                .0
                .catalog_model_for(meta.active_model_key.as_deref(), &meta.model),
            None => self.model_catalog().get(&meta.model),
        };
        let levels = match entry {
            Some(model) => model.effective_supported_efforts(),
            None => ReasoningEffort::ALL.to_vec(),
        };
        if levels.is_empty() {
            let model = self.model_display_name().to_owned();
            self.queue_model_warning(
                EFFORT_SWITCH_NOTICE_KEY,
                format_reasoning_effort_unsupported(&model),
            );
            return None;
        }
        Some(levels)
    }

    pub(super) fn queue_model_warning(&mut self, key: &str, message: impl Into<String>) {
        self.upsert_notice(
            Notice::new(key, NoticeSeverity::Warn, message).queued_for(MODEL_NOTICE_TTL),
        );
    }

    fn apply_concurrency_command(&mut self, cmd: ConcurrencyCmd) -> Option<AppAction> {
        match cmd {
            ConcurrencyCmd::Show => {
                let formatted = format_max_parallel_tool_calls(self.max_parallel_tool_calls());
                self.push_system_message(format!("Parallel tool concurrency: {formatted}"));
                None
            }
            ConcurrencyCmd::Set(limit) => {
                self.guard_writable(|_| Some(AppAction::SetMaxParallelToolCalls(limit)))
            }
        }
    }

    pub(super) fn request_session_mode(&mut self, mode: SessionMode) -> Option<AppAction> {
        if mode == SessionMode::Auto && !self.active_session().meta.has_permission_classifier {
            self.notify_auto_mode_requires_classifier();
            return None;
        }
        Some(self.select_session_mode(mode))
    }

    pub(super) fn select_session_mode(&mut self, mode: SessionMode) -> AppAction {
        self.mark_user_selected_session_mode();
        self.set_session_mode(mode);
        AppAction::SetSessionMode(mode)
    }

    pub(in crate::app) fn apply_session_mode(&mut self, mode: SessionMode) {
        self.set_session_mode(mode);
        self.push_system_message(format!("Session mode: {}", mode.display_name()));
    }
}

fn is_subagent_allowed_command_effect(effect: &CommandEffect) -> bool {
    match effect {
        CommandEffect::Local(local) => matches!(
            local,
            LocalEffect::OpenHelp(_)
                | LocalEffect::OpenContext
                | LocalEffect::OpenCodeBlockPicker(_)
                | LocalEffect::OpenPalette
                | LocalEffect::History(_)
                | LocalEffect::OpenOverlay(_)
                | LocalEffect::SystemMessage(_)
        ),
        CommandEffect::Layout(cmd) => !matches!(
            cmd,
            LayoutCmd::Dock {
                pane: PaneKind::SideChat | PaneKind::Diff,
                ..
            } | LayoutCmd::Toggle(LayoutToggleTarget::Pane(
                PaneKind::SideChat | PaneKind::Diff
            ))
        ),
        CommandEffect::Quit
        | CommandEffect::ClearScreen(_)
        | CommandEffect::ListPeers
        | CommandEffect::MouseCapture(_)
        | CommandEffect::Theme(_)
        | CommandEffect::CopyToClipboard(_)
        | CommandEffect::WriteFile { .. } => true,
        CommandEffect::Detach
        | CommandEffect::ArchiveSession
        | CommandEffect::ClearTranscript
        | CommandEffect::OpenResume(_)
        | CommandEffect::SubmitPrompt { .. }
        | CommandEffect::AskSideQuestion(_)
        | CommandEffect::Fork(_)
        | CommandEffect::SideChat(_)
        | CommandEffect::DiffPane(_)
        | CommandEffect::OpenDoctor
        | CommandEffect::Login { .. }
        | CommandEffect::Plugin(_)
        | CommandEffect::Compact(_)
        | CommandEffect::Recap
        | CommandEffect::Model(_)
        | CommandEffect::Profile(_)
        | CommandEffect::Effort(_)
        | CommandEffect::Concurrency(_)
        | CommandEffect::SetSessionMode(_)
        | CommandEffect::InvokePluginCommand { .. } => false,
    }
}

fn format_code_block_picker_item(
    one_based: usize,
    block: &CodeBlockSnippet,
    ascii: bool,
) -> String {
    let lang = if block.lang.is_empty() {
        "text"
    } else {
        block.lang.as_str()
    };
    let preview = crate::app::first_line_compact(&block.code).map_or_else(
        || "<empty>".to_owned(),
        |line| truncate_to_width(&line, CODE_PREVIEW_MAX_WIDTH, ascii),
    );
    let line_count = block.code.lines().count();
    let line_word = crate::pluralize(line_count, "line", "lines");
    format!("#{one_based}: [{lang}] {preview} ({line_count} {line_word})")
}
