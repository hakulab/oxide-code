//! Composer text input, inline attachment tokens, prompt history, and trigger state.

use ox_core::config::AttachmentsConfig;
use ox_core::message::ContentBlock;

use crate::app::types::{SpacedBlock, for_each_spaced_block};
use crate::input::history::PromptHistory;
use crate::input::text_input::TextInput;
use crate::input::tokens::{
    AttachmentStore, InlineTokenSpan, ResolvedSubmission, find_inline_token_spans,
    resolve_composer_blocks, span_containing, span_for_backspace, span_for_delete,
};
use crate::input::trigger::ActiveTrigger;
use crate::style::config::TuiGlyphsConfig;

#[derive(Debug)]
pub(in crate::app) struct ComposerState {
    pub(in crate::app) input: TextInput,
    pub(in crate::app) attachment_store: AttachmentStore,
    pub(in crate::app) attachment_max_bytes: usize,
    pub(in crate::app) history: PromptHistory,
    pub(in crate::app) active_trigger: Option<ActiveTrigger>,
    pub(in crate::app) cached_trigger_files: Option<Vec<String>>,
}

impl Default for ComposerState {
    fn default() -> Self {
        Self {
            input: TextInput::default(),
            attachment_store: AttachmentStore::default(),
            attachment_max_bytes: AttachmentsConfig::default().max_bytes,
            history: PromptHistory::default(),
            active_trigger: None,
            cached_trigger_files: None,
        }
    }
}

impl ComposerState {
    pub(in crate::app) const fn is_empty(&self) -> bool {
        self.input.is_empty()
    }

    pub(in crate::app) fn inline_token_spans(&self) -> Vec<InlineTokenSpan> {
        find_inline_token_spans(self.input.as_str(), &self.attachment_store)
    }

    pub(in crate::app) fn clear_all(&mut self) {
        self.input.clear();
        self.reset_history_browsing();
        self.prune_unreferenced_tokens();
        self.clear_trigger();
    }

    pub(in crate::app) fn clear_trigger(&mut self) {
        self.active_trigger = None;
        self.cached_trigger_files = None;
    }

    pub(in crate::app) fn set_input(&mut self, text: String) {
        self.input.set_text(text);
        self.reset_history_browsing();
        self.prune_unreferenced_tokens();
        self.clear_trigger();
    }

    pub(in crate::app) fn has_non_text_attachments(&self) -> bool {
        resolve_composer_blocks(self.input.as_str(), &self.attachment_store)
            .content
            .iter()
            .any(|block| !matches!(block, ContentBlock::Text { .. }))
    }

    pub(in crate::app) fn take_submission(&mut self) -> ResolvedSubmission {
        let raw = self.input.take_text();
        let resolved = resolve_composer_blocks(&raw, &self.attachment_store);
        self.reset_history_browsing();
        self.prune_unreferenced_tokens();
        resolved
    }

    pub(in crate::app) fn take_input(&mut self) -> String {
        let raw = self.input.take_text();
        self.reset_history_browsing();
        self.prune_unreferenced_tokens();
        raw
    }

    pub(in crate::app) fn insert_pasted_text(
        &mut self,
        text: &str,
        glyphs: &TuiGlyphsConfig,
    ) -> Result<(), ox_core::attachments::AttachmentLoadError> {
        let placeholder =
            self.attachment_store
                .insert_pasted_text(text, self.attachment_max_bytes, glyphs)?;
        self.snap_cursor_past_interior_token();
        self.input.insert_str(&placeholder);
        self.reset_history_browsing();
        Ok(())
    }

    pub(in crate::app) fn insert_attachments(
        &mut self,
        blocks: impl IntoIterator<Item = ContentBlock>,
        glyphs: &TuiGlyphsConfig,
    ) {
        let placeholders: Vec<String> = blocks
            .into_iter()
            .map(|block| self.attachment_store.insert(block, glyphs))
            .collect();
        if placeholders.is_empty() {
            return;
        }
        self.snap_cursor_past_interior_token();
        let joined = placeholders.join(" ");
        self.input.insert_str(&joined);
        self.reset_history_browsing();
    }

    pub(in crate::app) fn load_blocks(
        &mut self,
        blocks: Vec<ContentBlock>,
        base_attachment_id: usize,
        glyphs: &TuiGlyphsConfig,
    ) {
        self.input.set_text(String::new());
        self.reset_history_browsing();
        self.prune_unreferenced_tokens();
        self.attachment_store.reseed(base_attachment_id);
        let rendered = self.render_blocks_to_inline_text(blocks, glyphs);
        self.set_input(rendered);
    }

    pub(in crate::app) fn prepend_blocks(
        &mut self,
        blocks: Vec<ContentBlock>,
        glyphs: &TuiGlyphsConfig,
    ) {
        let prefix = self.render_blocks_to_inline_text(blocks, glyphs);
        if prefix.is_empty() {
            return;
        }
        if self.input.is_empty() {
            self.set_input(prefix);
        } else {
            let existing = self.input.as_str();
            let combined = format!("{prefix}\n{existing}");
            self.set_input(combined);
        }
    }

    fn prune_unreferenced_tokens(&mut self) {
        let input = &self.input;
        let history_draft = self.history.draft();
        let is_referenced = |placeholder: &str| {
            input.references_substring(placeholder)
                || history_draft.is_some_and(|draft| draft.contains(placeholder))
        };
        self.attachment_store.retain_referenced(is_referenced);
    }

    fn render_blocks_to_inline_text(
        &mut self,
        blocks: Vec<ContentBlock>,
        glyphs: &TuiGlyphsConfig,
    ) -> String {
        let mut out = String::new();
        for_each_spaced_block(blocks, |item| match item {
            SpacedBlock::Text(text) => out.push_str(text),
            SpacedBlock::Attachment(block) => {
                let token = self.attachment_store.insert(block, glyphs);
                out.push_str(&token);
            }
        });
        out
    }

    fn snap_cursor_past_interior_token(&mut self) {
        if let Some(span) = self.token_span_containing(self.input.cursor()) {
            self.input.set_cursor(span.end);
        }
    }

    pub(in crate::app) fn backspace_at_cursor(&mut self) {
        if let Some(span) = span_for_backspace(
            self.input.as_str(),
            self.input.cursor(),
            &self.attachment_store,
        ) {
            self.input.replace_range(span.start, span.end, "");
        } else {
            self.input.backspace();
        }
    }

    pub(in crate::app) fn delete_at_cursor(&mut self) {
        if let Some(span) = span_for_delete(
            self.input.as_str(),
            self.input.cursor(),
            &self.attachment_store,
        ) {
            self.input.replace_range(span.start, span.end, "");
        } else {
            self.input.delete();
        }
    }

    pub(in crate::app) fn move_left(&mut self) {
        self.input.move_left();
        if let Some(span) = self.token_span_containing(self.input.cursor()) {
            self.input.set_cursor(span.start);
        }
    }

    pub(in crate::app) fn move_right(&mut self) {
        self.input.move_right();
        if let Some(span) = self.token_span_containing(self.input.cursor()) {
            self.input.set_cursor(span.end);
        }
    }

    pub(in crate::app) fn move_up(&mut self) -> bool {
        if !self.input.move_up() {
            return false;
        }
        self.snap_cursor_to_nearest_token_boundary();
        true
    }

    pub(in crate::app) fn move_down(&mut self) -> bool {
        if !self.input.move_down() {
            return false;
        }
        self.snap_cursor_to_nearest_token_boundary();
        true
    }

    fn snap_cursor_to_nearest_token_boundary(&mut self) {
        let cursor = self.input.cursor();
        if let Some(span) = self.token_span_containing(cursor) {
            let target = if cursor - span.start <= span.end - cursor {
                span.start
            } else {
                span.end
            };
            self.input.set_cursor(target);
        }
    }

    pub(in crate::app) fn move_word_left(&mut self) {
        let target = self.word_left_boundary();
        self.input.set_cursor(target);
    }

    pub(in crate::app) fn move_word_right(&mut self) {
        let target = self.word_right_boundary();
        self.input.set_cursor(target);
    }

    pub(in crate::app) fn kill_word_left(&mut self) {
        let cursor = self.input.cursor();
        let start = self.word_left_boundary();
        self.input.kill_range(start, cursor);
    }

    pub(in crate::app) fn kill_word_right(&mut self) {
        let cursor = self.input.cursor();
        let end = self.word_right_boundary();
        self.input.kill_range(cursor, end);
    }

    fn word_left_boundary(&self) -> usize {
        let target = self.input.word_left_offset();
        self.token_span_containing(target)
            .map_or(target, |span| span.start)
    }

    fn word_right_boundary(&self) -> usize {
        let target = self.input.word_right_offset();
        self.token_span_containing(target)
            .map_or(target, |span| span.end)
    }

    fn token_span_containing(&self, offset: usize) -> Option<InlineTokenSpan> {
        span_containing(self.input.as_str(), offset, &self.attachment_store)
    }

    pub(in crate::app) fn history_prev(&mut self) {
        if let Some(entry) = self.history.prev(self.input.as_str()) {
            self.input.set_text(entry);
        }
    }

    pub(in crate::app) fn history_next(&mut self) -> bool {
        let Some(entry) = self.history.next() else {
            return false;
        };
        self.input.set_text(entry);
        true
    }

    pub(in crate::app) fn reset_history_browsing(&mut self) {
        self.history.reset_browsing();
    }
}
