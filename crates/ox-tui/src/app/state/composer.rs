//! Composer text input, inline attachment tokens, prompt history, and trigger state.

use ox_core::config::AttachmentsConfig;
use ox_core::message::ContentBlock;

use crate::app::types::{SpacedBlock, for_each_spaced_block};
use crate::input::history::{PromptHistory, sanitize_ghost_suffix};
use crate::input::text_input::TextInput;
use crate::input::tokens::{
    AttachmentStore, InlineTokenSpan, ResolvedSubmission, find_inline_token_spans,
    resolve_composer_blocks, span_containing, span_for_backspace, span_for_delete,
};
use crate::input::trigger::{ActiveTrigger, parse_shell_prefix};
use crate::style::config::{TuiGlyphsConfig, TuiTriggerConfig};

#[derive(Debug)]
pub(in crate::app) struct ComposerState {
    pub(in crate::app) input: TextInput,
    pub(in crate::app) attachment_store: AttachmentStore,
    pub(in crate::app) attachment_max_bytes: usize,
    pub(in crate::app) history: PromptHistory,
    pub(in crate::app) active_trigger: Option<ActiveTrigger>,
    pub(in crate::app) cached_trigger_files: Option<Vec<String>>,
    pub(in crate::app) ghost_suffix: Option<String>,
    pub(in crate::app) ghost_dismissed: bool,
    pub(in crate::app) draft_seq: u64,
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
            ghost_suffix: None,
            ghost_dismissed: false,
            draft_seq: 0,
        }
    }
}

impl ComposerState {
    pub(in crate::app) const fn is_empty(&self) -> bool {
        self.input.is_empty()
    }

    pub(in crate::app) fn is_ghost_eligible(&self, triggers: TuiTriggerConfig) -> bool {
        !self.ghost_dismissed
            && self.active_trigger.is_none()
            && !self.input.is_empty()
            && self.input.cursor() == self.input.as_str().len()
            && !parse_shell_prefix(self.input.as_str(), triggers)
                .is_some_and(|prefix| prefix.body.is_empty())
    }

    pub(in crate::app) fn ghost_suffix(&self, triggers: TuiTriggerConfig) -> Option<&str> {
        if self.is_ghost_eligible(triggers) {
            self.ghost_suffix.as_deref()
        } else {
            None
        }
    }

    pub(in crate::app) const fn draft_seq(&self) -> u64 {
        self.draft_seq
    }

    pub(in crate::app) fn has_active_ghost(&self, triggers: TuiTriggerConfig) -> bool {
        self.ghost_suffix(triggers).is_some()
    }

    pub(in crate::app) fn clear_ghost(&mut self) {
        self.ghost_suffix = None;
        self.ghost_dismissed = false;
        self.bump_draft_seq();
    }

    pub(in crate::app) fn dismiss_ghost(&mut self, triggers: TuiTriggerConfig) -> bool {
        if self.ghost_suffix(triggers).is_some() {
            self.ghost_suffix = None;
            self.ghost_dismissed = true;
            self.bump_draft_seq();
            true
        } else {
            false
        }
    }

    pub(in crate::app) fn recompute_local_ghost(&mut self) {
        self.ghost_dismissed = false;
        self.bump_draft_seq();
        if self.active_trigger.is_none()
            && !self.input.is_empty()
            && self.input.cursor() == self.input.as_str().len()
        {
            self.ghost_suffix = self.history.prefix_suggestion(self.input.as_str());
        } else {
            self.ghost_suffix = None;
        }
    }

    pub(in crate::app) fn accept_ghost_suffix(&mut self, triggers: TuiTriggerConfig) -> bool {
        if !self.has_active_ghost(triggers) {
            return false;
        }
        let Some(suffix) = self.ghost_suffix.take() else {
            return false;
        };
        self.input.insert_str(&suffix);
        self.reset_history_browsing();
        self.ghost_dismissed = false;
        self.bump_draft_seq();
        true
    }

    pub(in crate::app) fn apply_plugin_ghost_suggestion(
        &mut self,
        draft_seq: u64,
        raw_suggestion: Option<&str>,
        triggers: TuiTriggerConfig,
    ) -> bool {
        if draft_seq != self.draft_seq || !self.is_ghost_eligible(triggers) {
            return false;
        }
        let Some(raw) = raw_suggestion else {
            return false;
        };
        let Some(suffix) = sanitize_ghost_suffix(self.input.as_str(), raw) else {
            return false;
        };
        if self.ghost_suffix.as_deref() == Some(suffix.as_str()) {
            return false;
        }
        self.ghost_suffix = Some(suffix);
        true
    }

    fn bump_draft_seq(&mut self) {
        self.draft_seq = self.draft_seq.wrapping_add(1);
    }

    pub(in crate::app) fn inline_token_spans(&self) -> Vec<InlineTokenSpan> {
        find_inline_token_spans(self.input.as_str(), &self.attachment_store)
    }

    pub(in crate::app) fn clear_all(&mut self) {
        self.input.clear();
        self.reset_history_browsing();
        self.prune_unreferenced_tokens();
        self.clear_trigger();
        self.clear_ghost();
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
        self.recompute_local_ghost();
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
        self.clear_ghost();
        resolved
    }

    pub(in crate::app) fn take_input(&mut self) -> String {
        let raw = self.input.take_text();
        self.reset_history_browsing();
        self.prune_unreferenced_tokens();
        self.clear_ghost();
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
        self.recompute_local_ghost();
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
        self.recompute_local_ghost();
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
        self.recompute_local_ghost();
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
        self.recompute_local_ghost();
    }

    pub(in crate::app) fn move_left(&mut self) {
        self.input.move_left();
        if let Some(span) = self.token_span_containing(self.input.cursor()) {
            self.input.set_cursor(span.start);
        }
        self.recompute_local_ghost();
    }

    pub(in crate::app) fn move_right(&mut self) {
        self.input.move_right();
        if let Some(span) = self.token_span_containing(self.input.cursor()) {
            self.input.set_cursor(span.end);
        }
        self.recompute_local_ghost();
    }

    pub(in crate::app) fn move_up(&mut self) -> bool {
        if !self.input.move_up() {
            return false;
        }
        self.snap_cursor_to_nearest_token_boundary();
        self.recompute_local_ghost();
        true
    }

    pub(in crate::app) fn move_down(&mut self) -> bool {
        if !self.input.move_down() {
            return false;
        }
        self.snap_cursor_to_nearest_token_boundary();
        self.recompute_local_ghost();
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
        self.recompute_local_ghost();
    }

    pub(in crate::app) fn move_word_right(&mut self) {
        let target = self.word_right_boundary();
        self.input.set_cursor(target);
        self.recompute_local_ghost();
    }

    pub(in crate::app) fn kill_word_left(&mut self) {
        let cursor = self.input.cursor();
        let start = self.word_left_boundary();
        self.input.kill_range(start, cursor);
        self.recompute_local_ghost();
    }

    pub(in crate::app) fn kill_word_right(&mut self) {
        let cursor = self.input.cursor();
        let end = self.word_right_boundary();
        self.input.kill_range(cursor, end);
        self.recompute_local_ghost();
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
            self.recompute_local_ghost();
        }
    }

    pub(in crate::app) fn history_next(&mut self) -> bool {
        let Some(entry) = self.history.next() else {
            return false;
        };
        self.input.set_text(entry);
        self.recompute_local_ghost();
        true
    }

    pub(in crate::app) fn reset_history_browsing(&mut self) {
        self.history.reset_browsing();
    }
}
