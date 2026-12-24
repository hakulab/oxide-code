//! Fullscreen entry viewer state, copy extraction, and keyboard dispatch for [`App`].

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::message::BackgroundNotification;
use ox_protocol::display::DisplayBlock;

use super::{
    App, AppAction, EntryViewerSource, EntryViewerState, FullscreenMode, ToolCallStatus,
    TopScrollState, TranscriptEntry, ViewerLinesCache,
};

impl EntryViewerState {
    pub(crate) fn new(
        source: EntryViewerSource,
        entry_idx: usize,
        entry: TranscriptEntry,
        return_to: Option<Box<FullscreenMode>>,
    ) -> Self {
        Self {
            source,
            entry_idx,
            entry,
            scroll: TopScrollState::new(),
            return_to,
            cache: ViewerLinesCache::new(),
        }
    }

    pub(crate) fn scroll_by(&self, lines: u16, up: bool) {
        self.scroll.scroll_by(lines, up);
    }

    pub(crate) fn page_step(&self) -> u16 {
        self.scroll.page_scroll_step()
    }

    pub(crate) fn scroll_to_top(&self) {
        self.scroll.scroll_to_top();
    }

    pub(crate) fn scroll_to_bottom(&self) {
        self.scroll.scroll_to_bottom();
    }

    #[must_use]
    pub fn copy_text(&self) -> Option<String> {
        entry_viewer_copy_text(&self.entry)
    }

    pub(crate) fn copy_action(&self) -> Option<AppAction> {
        self.copy_text().map(AppAction::CopyToClipboard)
    }
}

#[must_use]
pub(crate) fn entry_viewer_copy_text(entry: &TranscriptEntry) -> Option<String> {
    match entry {
        TranscriptEntry::ToolCall {
            arguments,
            status,
            display,
            ..
        } => {
            match status {
                ToolCallStatus::Ok(text) | ToolCallStatus::Error(text) if !text.is_empty() => {
                    return Some(text.clone());
                }
                ToolCallStatus::Running(_) | ToolCallStatus::Ok(_) | ToolCallStatus::Error(_) => {}
            }

            if let Some(display) = display {
                let mut parts = Vec::new();
                for block in &display.blocks {
                    match block {
                        DisplayBlock::Code { content, .. }
                        | DisplayBlock::Diff { content, .. }
                        | DisplayBlock::Markdown { content, .. }
                        | DisplayBlock::Text { content, .. }
                            if !content.is_empty() =>
                        {
                            parts.push(content.clone());
                        }
                        DisplayBlock::Fields { fields, .. } if !fields.is_empty() => {
                            let joined = fields
                                .iter()
                                .map(|field| {
                                    let key = &field.key;
                                    let value = &field.value;
                                    format!("{key}: {value}")
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            parts.push(joined);
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    return Some(parts.join("\n\n"));
                }
            }

            (!arguments.trim().is_empty()).then(|| arguments.clone())
        }

        TranscriptEntry::Thinking(text) => {
            let trimmed = text.trim_end();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }

        TranscriptEntry::Shell {
            command, output, ..
        } => {
            if !output.is_empty() {
                Some(output.clone())
            } else if !command.is_empty() {
                Some(command.clone())
            } else {
                None
            }
        }

        TranscriptEntry::CompactionSummary { summary, .. } => {
            let trimmed = summary.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }

        TranscriptEntry::BackgroundNotification { notifications } => {
            notification_copy_text(notifications)
        }

        TranscriptEntry::User(text)
        | TranscriptEntry::Assistant(text)
        | TranscriptEntry::System(text)
        | TranscriptEntry::Markdown(text)
        | TranscriptEntry::Recap { content: text } => (!text.is_empty()).then(|| text.clone()),
    }
}

fn notification_copy_text(notifications: &[BackgroundNotification]) -> Option<String> {
    let parts: Vec<String> = notifications
        .iter()
        .filter_map(|item| {
            let (header, body) = match item {
                BackgroundNotification::Subagent(n) => {
                    let body = if n.detail.trim().is_empty() {
                        n.summary.trim()
                    } else {
                        n.detail.trim()
                    };
                    (n.agent_name.as_str(), body.to_owned())
                }
                BackgroundNotification::Task(t) => {
                    let mut lines = Vec::new();
                    let text = t.detail.trim();
                    if !text.is_empty() {
                        lines.push(text.to_owned());
                    }
                    if let Some(path) = t
                        .output_path
                        .as_deref()
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                    {
                        lines.push(format!("Output log: {path}"));
                    }
                    let name = if t.label.trim().is_empty() {
                        t.task_id.as_str()
                    } else {
                        t.label.as_str()
                    };
                    (name, lines.join("\n"))
                }
            };
            if body.is_empty() {
                None
            } else if notifications.len() > 1 {
                Some(format!("[{header}]\n{body}"))
            } else {
                Some(body)
            }
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

impl App {
    pub fn open_entry_viewer(&mut self, source: EntryViewerSource, entry_idx: usize) -> bool {
        if self.active_permission.is_some() || !self.queued_permissions.is_empty() {
            return false;
        }
        let entry = match source {
            EntryViewerSource::Transcript => self.transcript.entries.get(entry_idx).cloned(),
            EntryViewerSource::Rewind => {
                if !matches!(self.fullscreen, Some(FullscreenMode::Rewind(_))) {
                    return false;
                }
                self.transcript.entries.get(entry_idx).cloned()
            }
            EntryViewerSource::SideChat => self
                .side_chat
                .as_ref()
                .and_then(|side| side.entries.get(entry_idx).cloned()),
            EntryViewerSource::TaskPreview => {
                let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_ref() else {
                    return false;
                };
                self.tasks
                    .records()
                    .iter()
                    .find(|record| record.id == state.task_id)
                    .and_then(|record| {
                        entry_idx
                            .checked_sub(record.evicted_entries())
                            .and_then(|local_idx| record.entries.get(local_idx))
                            .cloned()
                    })
            }
        };
        let Some(entry) = entry else {
            return false;
        };

        let return_to = match source {
            EntryViewerSource::TaskPreview | EntryViewerSource::Rewind => {
                self.fullscreen.take().map(Box::new)
            }
            EntryViewerSource::Transcript | EntryViewerSource::SideChat => None,
        };

        self.clear_overlay();
        self.composer.clear_trigger();
        self.last_click = None;
        self.set_fullscreen(FullscreenMode::EntryViewer(EntryViewerState::new(
            source, entry_idx, entry, return_to,
        )));
        true
    }

    pub fn close_entry_viewer(&mut self) {
        let Some(FullscreenMode::EntryViewer(state)) = self.fullscreen.take() else {
            return;
        };
        self.fullscreen_notice = None;
        self.cancel_mouse_gesture();
        self.last_click = None;
        if let Some(previous) = state.return_to {
            let restored_task_preview = matches!(*previous, FullscreenMode::TaskPreview(_));
            self.fullscreen = Some(*previous);
            if restored_task_preview {
                self.sync_task_preview_target(None);
            }
        } else if self.overlay.is_none() && self.active_permission.is_none() {
            self.promote_next_permission();
        }
    }

    pub(super) fn handle_entry_viewer_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        match (key.code, key.modifiers) {
            (KeyCode::Down | KeyCode::Char('j'), KeyModifiers::NONE) => {
                if let Some(FullscreenMode::EntryViewer(state)) = self.fullscreen.as_ref() {
                    state.scroll_by(1, false);
                }
                None
            }

            (KeyCode::Up | KeyCode::Char('k'), KeyModifiers::NONE) => {
                if let Some(FullscreenMode::EntryViewer(state)) = self.fullscreen.as_ref() {
                    state.scroll_by(1, true);
                }
                None
            }

            (KeyCode::PageDown, KeyModifiers::NONE) => {
                if let Some(FullscreenMode::EntryViewer(state)) = self.fullscreen.as_ref() {
                    let step = state.page_step();
                    state.scroll_by(step, false);
                }
                None
            }

            (KeyCode::PageUp, KeyModifiers::NONE) => {
                if let Some(FullscreenMode::EntryViewer(state)) = self.fullscreen.as_ref() {
                    let step = state.page_step();
                    state.scroll_by(step, true);
                }
                None
            }

            (KeyCode::Home | KeyCode::Char('g'), KeyModifiers::NONE) => {
                if let Some(FullscreenMode::EntryViewer(state)) = self.fullscreen.as_ref() {
                    state.scroll_to_top();
                }
                None
            }

            (KeyCode::End, KeyModifiers::NONE)
            | (KeyCode::Char('G'), KeyModifiers::SHIFT | KeyModifiers::NONE) => {
                if let Some(FullscreenMode::EntryViewer(state)) = self.fullscreen.as_ref() {
                    state.scroll_to_bottom();
                }
                None
            }

            (KeyCode::Char('c' | 'y'), KeyModifiers::NONE) => {
                let Some(FullscreenMode::EntryViewer(state)) = self.fullscreen.as_ref() else {
                    return None;
                };
                state.copy_action()
            }

            (KeyCode::Esc | KeyCode::Char('q'), KeyModifiers::NONE) => {
                self.close_entry_viewer();
                None
            }

            _ => None,
        }
    }
}
