//! Bracketed paste and attachment dispatch for [`App`].

use std::path::PathBuf;
use std::time::Instant;

use ox_core::attachments::{attachment_from_bytes, load_attachment_from_path};

use crate::app::session_view::active_session_mut_in;
use crate::app::{App, FocusTarget, FullscreenMode, NormalFocus};
use crate::clipboard::is_remote_session;
use crate::input::paste::{
    normalize_pasted_text, parse_missing_local_media_paths, parse_pasted_data_uri,
    parse_pasted_file_paths,
};

impl App {
    /// Folds long composer pastes into placeholder chips, flattens newlines in `TaskPreview`
    /// drafts, extends an active permission guard on non-empty overlay pastes while ignoring the
    /// text, and ignores pastes in other fullscreen modes, `TaskStrip`, and `DiffPane`.
    pub fn handle_paste(&mut self, text: String) {
        let now = self.task_clock_now();
        self.handle_paste_at(text, now);
    }

    pub fn handle_paste_at(&mut self, text: String, now: Instant) {
        self.handle_paste_with_remote_at(text, is_remote_session(), now);
    }

    #[cfg(test)]
    pub(in crate::app) fn handle_paste_with_remote(&mut self, text: String, is_remote: bool) {
        let now = self.task_clock_now();
        self.handle_paste_with_remote_at(text, is_remote, now);
    }

    fn handle_paste_with_remote_at(&mut self, text: String, is_remote: bool, now: Instant) {
        self.clear_pending_chord_at(now);
        self.cancel_mouse_gesture();
        _ = self.clear_pending_quit_at(now);
        match self.focus_target() {
            FocusTarget::Fullscreen => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut()
                    && let Some(draft) = state.message_draft.as_mut()
                {
                    let flattened = normalize_pasted_text(text).replace('\n', " ");
                    let cursor = draft.floor_char_boundary(state.message_cursor.min(draft.len()));
                    draft.insert_str(cursor, &flattened);
                    state.message_cursor = cursor + flattened.len();
                    if !flattened.is_empty() {
                        active_session_mut_in(&mut self.sessions, &self.focused)
                            .activity
                            .record_typing(now);
                    }
                }
                return;
            }
            FocusTarget::Overlay => {
                if !text.is_empty() {
                    self.extend_permission_guard(now);
                }
                return;
            }
            FocusTarget::Normal(NormalFocus::TaskStrip | NormalFocus::DiffPane) => return,
            FocusTarget::Normal(NormalFocus::SideChat) => {
                self.handle_side_chat_paste(text, now);
                return;
            }
            FocusTarget::Normal(NormalFocus::Composer) => {}
        }
        if let Some(parsed) =
            parse_pasted_data_uri(&text, self.active_session().composer.attachment_max_bytes)
        {
            match parsed {
                Ok(img) => {
                    self.attach_bytes(&img.bytes, img.media_type, Some(img.filename.to_owned()));
                }
                Err(err) => {
                    self.push_system_message(format!("failed to attach pasted image: {err}"));
                }
            }
            return;
        }
        let media_paths = parse_pasted_file_paths(&text);
        if !media_paths.is_empty() {
            self.attach_pasted_paths(media_paths);
            return;
        }
        if is_remote {
            let missing_local = parse_missing_local_media_paths(&text);
            if let Some(first) = missing_local.first() {
                self.push_system_message(format!(
                    "Cannot attach `{}`: file does not exist on this remote host (it looks like a \
                     local workstation path). Paste a `data:image/...;base64,...` URI or copy the \
                     file with `scp`.",
                    first.display()
                ));
                return;
            }
        }
        let normalized = normalize_pasted_text(text);
        self.insert_normalized_composer_paste(&normalized, now);
        self.refresh_trigger();
        self.evaluate_hints();
    }

    fn insert_normalized_composer_paste(&mut self, normalized: &str, now: Instant) {
        let triggers = self.tui_config.input.triggers;
        let max_lines = self.tui_config.input.paste.fold_lines;
        let max_chars = self.tui_config.input.paste.fold_chars;
        let trimmed_paste = normalized.trim_start();
        let line_count = normalized.lines().count();
        let char_count = normalized.chars().count();
        let paste_err = {
            let session = active_session_mut_in(&mut self.sessions, &self.focused);
            let trimmed_input = session.composer.input.as_str().trim_start();
            let inline_prefix_mode = trimmed_input.starts_with(triggers.shell)
                || trimmed_input.starts_with(triggers.command)
                || (trimmed_input.is_empty()
                    && (trimmed_paste.starts_with(triggers.shell)
                        || trimmed_paste.starts_with(triggers.command)));
            if inline_prefix_mode || (line_count <= max_lines && char_count <= max_chars) {
                session.composer.input.insert_str(normalized);
                if !normalized.is_empty() {
                    session.activity.record_typing(now);
                }
                session.composer.reset_history_browsing();
                None
            } else {
                match session
                    .composer
                    .insert_pasted_text(normalized, &self.tui_config.glyphs)
                {
                    Ok(()) => {
                        session.activity.record_typing(now);
                        None
                    }
                    Err(err) => Some(err),
                }
            }
        };
        if let Some(err) = paste_err {
            self.push_system_message(format!("failed to attach pasted text: {err}"));
        }
    }

    pub fn attach_bytes(
        &mut self,
        bytes: &[u8],
        media_type: impl Into<String>,
        filename: Option<String>,
    ) {
        let media_type = media_type.into();
        let filename = filename.or_else(|| Some(default_pasted_filename(&media_type).to_owned()));
        let max_bytes = self.active_session().composer.attachment_max_bytes;
        match attachment_from_bytes(bytes, media_type, filename, max_bytes) {
            Ok(block) => {
                let session = active_session_mut_in(&mut self.sessions, &self.focused);
                session
                    .composer
                    .insert_attachments([block], &self.tui_config.glyphs);
                self.refresh_trigger();
                self.evaluate_hints();
            }
            Err(err) => self.push_system_message(format!("failed to attach image: {err}")),
        }
    }

    fn attach_pasted_paths(&mut self, paths: Vec<PathBuf>) {
        let max_bytes = self.active_session().composer.attachment_max_bytes;
        let mut blocks = Vec::new();
        for path in paths {
            match load_attachment_from_path(&path, max_bytes) {
                Ok(block) => blocks.push(block),
                Err(err) => {
                    self.push_system_message(format!("failed to attach {}: {err}", path.display()));
                }
            }
        }
        if !blocks.is_empty() {
            let session = active_session_mut_in(&mut self.sessions, &self.focused);
            session
                .composer
                .insert_attachments(blocks, &self.tui_config.glyphs);
            self.refresh_trigger();
            self.evaluate_hints();
        }
    }
}

fn default_pasted_filename(media_type: &str) -> &'static str {
    match media_type {
        "image/png" => "clipboard.png",
        "image/jpeg" => "clipboard.jpg",
        "image/webp" => "clipboard.webp",
        "image/gif" => "clipboard.gif",
        _ => "clipboard.bin",
    }
}
