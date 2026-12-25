//! Slash-command dispatch, effect execution, and command picker overlays for [`App`].

use std::path::Path;

use ox_core::client::{ReasoningEffort, format_reasoning_effort_unsupported};
use ox_core::config::MODEL_SWITCHING_UNAVAILABLE_MESSAGE;
use ox_core::context::format_context_breakdown_markdown;
use ox_core::message::ContentBlock;
use ox_core::permissions::SessionMode;
use ox_core::session::SessionError;

use crate::app::{
    ARCHIVED_ANCESTOR_UNARCHIVE_WARN, App, AppAction, BUSY_COMMAND_NOTICE_KEY, CodeBlockSurface,
    EFFORT_SWITCH_NOTICE_KEY, MODEL_NOTICE_TTL, MODEL_SWITCH_NOTICE_KEY, OverlayKind,
    SESSION_ARCHIVE_NOTICE_KEY, with_session_store,
};
use crate::input::command::{
    CommandContext, CommandEffect, DiffPaneCmd, HistoryCmd, MouseCaptureCmd, PluginCmd, SideChatCmd,
};
use crate::input::overlay::Overlay;
use crate::notices::{Notice, NoticeSeverity};
use crate::render::markdown::CodeBlockSnippet;
use crate::render::wrapping::truncate_to_width;

const CODE_PREVIEW_MAX_WIDTH: usize = 50;

impl App {
    pub(in crate::app) fn dispatch_command(
        &self,
        input: &str,
        prefix: char,
    ) -> Option<CommandEffect> {
        let ctx = self.command_context();
        self.commands.dispatch(input, prefix, &ctx)
    }

    pub(super) fn command_context(&self) -> CommandContext<'_> {
        let now_secs = u64::try_from(self.wall_clock_now_ms() / 1_000).unwrap_or(0);
        CommandContext {
            entries: &self.transcript.entries,
            model: self.model_display_name(),
            session_id: self.session.session_id.as_deref(),
            cwd: self.session.cwd.as_deref().map(Path::new),
            keymap: &self.keymap,
            registry: &self.commands,
            now_secs,
        }
    }

    pub(in crate::app) fn apply_command_effect(
        &mut self,
        effect: CommandEffect,
    ) -> Option<AppAction> {
        match effect {
            CommandEffect::Quit => self.request_quit(),

            CommandEffect::ArchiveSession => self.guard_idle(
                "Cannot archive session while the agent is busy.",
                AppAction::ArchiveSession,
            ),

            CommandEffect::UnarchiveSession => {
                self.unarchive_current_session();
                None
            }

            CommandEffect::ClearTranscript => self.guard_idle(
                "Cannot clear transcript while the agent is busy.",
                AppAction::Clear,
            ),

            CommandEffect::ClearScreen(keep_turns) => {
                self.clear_screen(keep_turns);
                Some(AppAction::ClearScreen)
            }

            CommandEffect::OpenPalette
            | CommandEffect::History(_)
            | CommandEffect::OpenRewind { .. }
            | CommandEffect::SystemMessage(_)
            | CommandEffect::MarkdownMessage(_)
            | CommandEffect::OpenOverlay(_)
            | CommandEffect::OpenContext
            | CommandEffect::OpenModePicker
            | CommandEffect::OpenCodeBlockPicker(_) => {
                self.apply_local_command_effect(effect);
                None
            }

            CommandEffect::ListPeers => Some(AppAction::ListPeers),

            CommandEffect::OpenResume(session_id) => self.apply_resume_command(session_id),

            CommandEffect::SubmitPrompt {
                text,
                loaded_skills,
            } => self.guard_idle(
                "Cannot submit prompt while the agent is busy.",
                AppAction::Submit {
                    content: vec![ContentBlock::Text { text }],
                    loaded_skills,
                    display_content: None,
                },
            ),

            CommandEffect::AskSideQuestion(question) => Some(AppAction::AskSideQuestion(question)),

            CommandEffect::Fork(turn_index) => self.guard_idle(
                "Cannot fork session while the agent is busy.",
                AppAction::Fork {
                    turn_index,
                    prefill: None,
                },
            ),

            CommandEffect::SideChat(cmd) => self.apply_side_chat_command(cmd),

            CommandEffect::DiffPane(cmd) => self.apply_diff_pane_command(cmd),

            CommandEffect::MouseCapture(cmd) => Some(self.apply_mouse_capture_command(cmd)),

            CommandEffect::OpenDoctor => Some(self.open_doctor_overlay()),

            CommandEffect::Plugin(cmd) => self.apply_plugin_command(cmd),

            CommandEffect::Compact(focus) => self.apply_compact_command(focus),

            CommandEffect::Recap => self.apply_recap_command(),

            CommandEffect::Model(target) => self.apply_model_command(target),

            CommandEffect::Theme(target) => self.apply_theme_command(target),

            CommandEffect::Effort(level) => self.apply_effort_command(level),

            CommandEffect::SetSessionMode(mode) => self.request_session_mode(mode),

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

    fn guard_idle(&mut self, busy_message: &str, action: AppAction) -> Option<AppAction> {
        if self.is_busy() {
            self.push_notice(BUSY_COMMAND_NOTICE_KEY, NoticeSeverity::Warn, busy_message);
            None
        } else {
            Some(action)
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
            self.session.session_id.as_deref().map(str::to_owned),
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

    pub(crate) fn clear_transcript(&mut self) {
        self.clear_pending_compact();
        self.transcript.clear();
        self.clear_copied_code_block_for(CodeBlockSurface::Transcript);
        self.usage.reset_context();
        self.usage.session_cost_micros = None;
    }

    fn apply_local_command_effect(&mut self, effect: CommandEffect) {
        match effect {
            CommandEffect::OpenPalette => self.open_palette(),
            CommandEffect::History(cmd) => self.apply_history_command(cmd),
            CommandEffect::OpenRewind { prefill } => self.open_rewind_picker(prefill),
            CommandEffect::SystemMessage(msg) => self.push_system_message(msg),
            CommandEffect::MarkdownMessage(md) => self.push_markdown_message(md),
            CommandEffect::OpenOverlay(overlay) => self.open_overlay(overlay),
            CommandEffect::OpenContext => self.open_context_overlay(),
            CommandEffect::OpenModePicker => self.open_mode_picker(),
            CommandEffect::OpenCodeBlockPicker(blocks) => self.open_code_block_picker(blocks),
            _ => {}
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
                self.composer.history.clear();
                let cwd = self.normalized_cwd();
                if let (Some(store), Some(cwd)) =
                    (self.session.history_store.as_mut(), cwd.as_deref())
                {
                    store.clear_project(cwd);
                }
                self.push_system_message("Cleared prompt history for this project.");
            }
            HistoryCmd::ClearAll => {
                self.composer.history.clear();
                if let Some(store) = self.session.history_store.as_mut() {
                    store.clear_all();
                }
                self.push_system_message("Cleared prompt history for all projects.");
            }
        }
    }

    pub(in crate::app) fn open_context_overlay(&mut self) {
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
                self.close_side_chat();
                Some(AppAction::CancelSideChat)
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
                if self.diff_pane.visible {
                    Some(self.request_diff_refresh(true))
                } else {
                    Some(self.open_diff_pane(true))
                }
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
        if self.transcript.messages.is_empty() {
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
        let Some(resolver) = self.model_resolver() else {
            self.queue_model_warning(MODEL_SWITCH_NOTICE_KEY, MODEL_SWITCHING_UNAVAILABLE_MESSAGE);
            return;
        };

        let models = resolver.models();
        if models.is_empty() {
            let prefix = self.command_prefix();
            self.queue_model_warning(
                MODEL_SWITCH_NOTICE_KEY,
                format!("No configured models in config.toml (use {prefix}model <name>)"),
            );
            return;
        }

        let active_key = self.session.active_model_key.as_deref();
        let active_wire_model = self.session.model.as_str();
        let mut items = Vec::with_capacity(models.len());
        let mut model_keys = Vec::with_capacity(models.len());
        let mut selected = 0;

        for (idx, (key, cfg)) in models.iter().enumerate() {
            let is_active = match active_key {
                Some(active) => active == key,
                None => cfg.model == active_wire_model,
            };
            if is_active {
                selected = idx;
            }
            let suffix = if is_active { " (active)" } else { "" };
            let provider = &cfg.provider;
            let model = &cfg.model;
            let label = if key == model {
                format!("{key} ({provider}){suffix}")
            } else {
                format!("{key} - {model} ({provider}){suffix}")
            };
            items.push(label);
            model_keys.push(key.clone());
        }

        self.open_overlay_with_kind(
            Overlay::select_with_selected("Switch model", items, selected),
            OverlayKind::ModelPicker { model_keys },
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

        let current = self.session.reasoning_effort;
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
            Overlay::select_with_selected("Reasoning effort", items, selected),
            OverlayKind::EffortPicker { levels },
        );
    }

    pub(super) fn cycle_reasoning_effort(&mut self) -> Option<AppAction> {
        let levels = self.supported_efforts_or_warn()?;
        let next = match self.session.reasoning_effort {
            Some(current) => match levels.iter().position(|&level| level == current) {
                Some(idx) => levels[(idx + 1) % levels.len()],
                None => levels[0],
            },
            None => levels[0],
        };
        Some(AppAction::SetReasoningEffort(next))
    }

    fn supported_efforts_or_warn(&mut self) -> Option<Vec<ReasoningEffort>> {
        let entry = match &self.model_resolver {
            Some(slot) => slot.0.catalog_model_for(
                self.session.active_model_key.as_deref(),
                &self.session.model,
            ),
            None => self.model_catalog().get(&self.session.model),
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

    fn queue_model_warning(&mut self, key: &str, message: impl Into<String>) {
        self.upsert_notice(
            Notice::new(key, NoticeSeverity::Warn, message).queued_for(MODEL_NOTICE_TTL),
        );
    }

    pub(super) fn request_session_mode(&mut self, mode: SessionMode) -> Option<AppAction> {
        if mode == SessionMode::Auto && !self.session.has_permission_classifier {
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
    let preview = block
        .code
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map_or_else(
            || "<empty>".to_owned(),
            |line| truncate_preview(line, CODE_PREVIEW_MAX_WIDTH, ascii),
        );
    let line_count = block.code.lines().count();
    let line_word = crate::pluralize(line_count, "line", "lines");
    format!("#{one_based}: [{lang}] {preview} ({line_count} {line_word})")
}

fn truncate_preview(text: &str, max_width: usize, ascii: bool) -> String {
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_to_width(&collapsed, max_width, ascii)
}
