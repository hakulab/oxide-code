//! UTF-8-safe readline text input buffer and cursor editing primitives.

use std::collections::VecDeque;

const MAX_UNDO_HISTORY: usize = 100;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TextInput {
    text: String,
    cursor: usize,
    kill_buffer: String,
    undo_stack: VecDeque<(String, usize)>,
    redo_stack: VecDeque<(String, usize)>,
    coalesce_word_insert: bool,
}

impl TextInput {
    pub(crate) fn as_str(&self) -> &str {
        &self.text
    }

    pub(crate) const fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Byte offset within [`Self::as_str`].
    pub(crate) const fn cursor(&self) -> usize {
        self.cursor
    }

    #[cfg(test)]
    pub(crate) fn kill_buffer(&self) -> &str {
        &self.kill_buffer
    }

    /// Returns whether `needle` appears in the current text, kill buffer, or undo / redo stacks.
    #[must_use]
    pub(crate) fn references_substring(&self, needle: &str) -> bool {
        self.text.contains(needle)
            || self.kill_buffer.contains(needle)
            || self
                .undo_stack
                .iter()
                .any(|(text, _)| text.contains(needle))
            || self
                .redo_stack
                .iter()
                .any(|(text, _)| text.contains(needle))
    }

    /// Places cursor at the end and clears undo / redo history.
    pub(crate) fn set_text(&mut self, text: String) {
        self.cursor = text.len();
        self.text = text;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.coalesce_word_insert = false;
    }

    /// Resets cursor to `0` and clears undo / redo history.
    pub(crate) fn take_text(&mut self) -> String {
        self.cursor = 0;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.coalesce_word_insert = false;
        std::mem::take(&mut self.text)
    }

    /// Records an undo snapshot if non-empty.
    pub(crate) fn clear(&mut self) {
        if self.text.is_empty() {
            return;
        }
        self.push_undo_snapshot();
        self.coalesce_word_insert = false;
        self.text.clear();
        self.cursor = 0;
    }

    pub(crate) fn undo(&mut self) -> bool {
        let Some((prev_text, prev_cursor)) = self.undo_stack.pop_back() else {
            return false;
        };
        let current_text = std::mem::replace(&mut self.text, prev_text);
        let current_cursor = std::mem::replace(&mut self.cursor, prev_cursor);
        self.push_redo_entry((current_text, current_cursor));
        self.coalesce_word_insert = false;
        true
    }

    pub(crate) fn redo(&mut self) -> bool {
        let Some((next_text, next_cursor)) = self.redo_stack.pop_back() else {
            return false;
        };
        let current_text = std::mem::replace(&mut self.text, next_text);
        let current_cursor = std::mem::replace(&mut self.cursor, next_cursor);
        self.push_undo_entry((current_text, current_cursor));
        self.coalesce_word_insert = false;
        true
    }

    pub(crate) fn insert_char(&mut self, ch: char) {
        if is_word_char(ch) && self.coalesce_word_insert {
            self.redo_stack.clear();
        } else {
            self.push_undo_snapshot();
            self.coalesce_word_insert = is_word_char(ch);
        }
        self.cursor_mut().insert_char(ch);
    }

    pub(crate) fn insert_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        self.push_undo_snapshot();
        self.coalesce_word_insert = false;
        self.cursor_mut().insert_str(s);
    }

    pub(crate) fn replace_range(&mut self, start: usize, end: usize, replacement: &str) {
        if start == end && replacement.is_empty() {
            return;
        }
        self.push_undo_snapshot();
        self.coalesce_word_insert = false;
        self.text.replace_range(start..end, replacement);
        self.cursor = start + replacement.len();
    }

    pub(crate) fn set_cursor(&mut self, offset: usize) {
        self.coalesce_word_insert = false;
        self.cursor = self.text.floor_char_boundary(offset.min(self.text.len()));
    }

    pub(crate) fn word_left_offset(&self) -> usize {
        word_left_offset(&self.text, self.cursor)
    }

    pub(crate) fn word_right_offset(&self) -> usize {
        word_right_offset(&self.text, self.cursor)
    }

    pub(crate) fn move_left(&mut self) {
        self.coalesce_word_insert = false;
        self.cursor_mut().move_left();
    }

    pub(crate) fn move_right(&mut self) {
        self.coalesce_word_insert = false;
        self.cursor_mut().move_right();
    }

    /// Returns `false` when already on the first line.
    pub(crate) fn move_up(&mut self) -> bool {
        self.coalesce_word_insert = false;
        self.cursor_mut().move_up()
    }

    /// Returns `false` when already on the last line.
    pub(crate) fn move_down(&mut self) -> bool {
        self.coalesce_word_insert = false;
        self.cursor_mut().move_down()
    }

    pub(crate) fn move_home(&mut self) {
        self.coalesce_word_insert = false;
        self.cursor_mut().move_home();
    }

    pub(crate) fn move_end(&mut self) {
        self.coalesce_word_insert = false;
        self.cursor_mut().move_end();
    }

    pub(crate) fn move_line_start(&mut self) {
        self.coalesce_word_insert = false;
        self.cursor_mut().move_line_start();
    }

    pub(crate) fn move_line_end(&mut self) {
        self.coalesce_word_insert = false;
        self.cursor_mut().move_line_end();
    }

    pub(crate) fn move_word_left(&mut self) {
        self.coalesce_word_insert = false;
        self.cursor_mut().move_word_left();
    }

    pub(crate) fn move_word_right(&mut self) {
        self.coalesce_word_insert = false;
        self.cursor_mut().move_word_right();
    }

    pub(crate) fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.push_undo_snapshot();
        self.coalesce_word_insert = false;
        self.cursor_mut().backspace();
    }

    pub(crate) fn delete(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        self.push_undo_snapshot();
        self.coalesce_word_insert = false;
        self.cursor_mut().delete();
    }

    pub(crate) fn kill_range(&mut self, start: usize, end: usize) {
        if start >= end || end > self.text.len() {
            return;
        }
        self.push_undo_snapshot();
        self.coalesce_word_insert = false;
        self.kill_buffer = self.text.drain(start..end).collect();
        self.cursor = start;
    }

    pub(crate) fn kill_to_line_start(&mut self) {
        let before = (self.text.clone(), self.cursor);
        self.cursor_mut().kill_to_line_start();
        self.record_undo_if_changed(before);
    }

    pub(crate) fn kill_to_line_end(&mut self) {
        let before = (self.text.clone(), self.cursor);
        self.cursor_mut().kill_to_line_end();
        self.record_undo_if_changed(before);
    }

    pub(crate) fn kill_word_left(&mut self) {
        let before = (self.text.clone(), self.cursor);
        self.cursor_mut().kill_word_left();
        self.record_undo_if_changed(before);
    }

    pub(crate) fn kill_word_right(&mut self) {
        let before = (self.text.clone(), self.cursor);
        self.cursor_mut().kill_word_right();
        self.record_undo_if_changed(before);
    }

    pub(crate) fn yank(&mut self) {
        if self.kill_buffer.is_empty() {
            return;
        }
        self.push_undo_snapshot();
        self.coalesce_word_insert = false;
        self.cursor_mut().yank();
    }

    fn push_undo_snapshot(&mut self) {
        self.push_undo_entry((self.text.clone(), self.cursor));
        self.redo_stack.clear();
    }

    fn push_undo_entry(&mut self, entry: (String, usize)) {
        if self.undo_stack.len() >= MAX_UNDO_HISTORY {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(entry);
    }

    fn push_redo_entry(&mut self, entry: (String, usize)) {
        if self.redo_stack.len() >= MAX_UNDO_HISTORY {
            self.redo_stack.pop_front();
        }
        self.redo_stack.push_back(entry);
    }

    fn record_undo_if_changed(&mut self, before: (String, usize)) {
        if self.text != before.0 || self.cursor != before.1 {
            self.push_undo_entry(before);
            self.redo_stack.clear();
            self.coalesce_word_insert = false;
        }
    }

    fn cursor_mut(&mut self) -> TextCursor<'_> {
        TextCursor::with_kill_buffer(&mut self.text, &mut self.cursor, &mut self.kill_buffer)
    }
}

pub(crate) struct TextCursor<'a> {
    text: &'a mut String,
    cursor: &'a mut usize,
    kill_buffer: Option<&'a mut String>,
}

impl<'a> TextCursor<'a> {
    pub(crate) const fn new(text: &'a mut String, cursor: &'a mut usize) -> Self {
        Self {
            text,
            cursor,
            kill_buffer: None,
        }
    }

    pub(crate) const fn with_kill_buffer(
        text: &'a mut String,
        cursor: &'a mut usize,
        kill_buffer: &'a mut String,
    ) -> Self {
        Self {
            text,
            cursor,
            kill_buffer: Some(kill_buffer),
        }
    }

    pub(crate) fn insert_char(&mut self, ch: char) {
        self.text.insert(*self.cursor, ch);
        *self.cursor += ch.len_utf8();
    }

    pub(crate) fn insert_str(&mut self, s: &str) {
        self.text.insert_str(*self.cursor, s);
        *self.cursor += s.len();
    }

    pub(crate) fn move_left(&mut self) {
        *self.cursor = self.text.floor_char_boundary(self.cursor.saturating_sub(1));
    }

    pub(crate) fn move_right(&mut self) {
        *self.cursor = self.text.ceil_char_boundary(self.cursor.saturating_add(1));
    }

    /// Returns `false` when already on the first line.
    pub(crate) fn move_up(&mut self) -> bool {
        let cur_line_start = self.line_start_offset();
        if cur_line_start == 0 {
            return false;
        }
        let col = self.text[cur_line_start..*self.cursor].chars().count();
        let prev_line_end = cur_line_start - 1;
        let prev_line_start = self.text[..prev_line_end]
            .rfind('\n')
            .map_or(0, |idx| idx + 1);
        let prev_line = &self.text[prev_line_start..prev_line_end];
        let target_rel = prev_line
            .char_indices()
            .nth(col)
            .map_or(prev_line.len(), |(idx, _)| idx);
        *self.cursor = prev_line_start + target_rel;
        true
    }

    /// Returns `false` when already on the last line.
    pub(crate) fn move_down(&mut self) -> bool {
        let cur_line_end = self.line_end_offset();
        if cur_line_end >= self.text.len() {
            return false;
        }
        let cur_line_start = self.line_start_offset();
        let col = self.text[cur_line_start..*self.cursor].chars().count();
        let next_line_start = cur_line_end + 1;
        let next_line_end = self.text[next_line_start..]
            .find('\n')
            .map_or(self.text.len(), |rel| next_line_start + rel);
        let next_line = &self.text[next_line_start..next_line_end];
        let target_rel = next_line
            .char_indices()
            .nth(col)
            .map_or(next_line.len(), |(idx, _)| idx);
        *self.cursor = next_line_start + target_rel;
        true
    }

    pub(crate) const fn move_home(&mut self) {
        *self.cursor = 0;
    }

    pub(crate) const fn move_end(&mut self) {
        *self.cursor = self.text.len();
    }

    pub(crate) fn move_line_start(&mut self) {
        *self.cursor = self.line_start_offset();
    }

    pub(crate) fn move_line_end(&mut self) {
        *self.cursor = self.line_end_offset();
    }

    pub(crate) fn move_word_left(&mut self) {
        *self.cursor = self.word_left_offset();
    }

    pub(crate) fn move_word_right(&mut self) {
        *self.cursor = self.word_right_offset();
    }

    pub(crate) fn backspace(&mut self) {
        if *self.cursor == 0 {
            return;
        }
        let prev = self.text.floor_char_boundary(*self.cursor - 1);
        self.text.drain(prev..*self.cursor);
        *self.cursor = prev;
    }

    pub(crate) fn delete(&mut self) {
        if *self.cursor >= self.text.len() {
            return;
        }
        let next = self.text.ceil_char_boundary(*self.cursor + 1);
        self.text.drain(*self.cursor..next);
    }

    pub(crate) fn kill_to_line_start(&mut self) {
        let start = self.line_start_offset();
        if start < *self.cursor {
            let killed: String = self.text.drain(start..*self.cursor).collect();
            self.record_kill(killed);
            *self.cursor = start;
        }
    }

    /// Also kills a trailing `\n` when the cursor is already at the end of a line.
    pub(crate) fn kill_to_line_end(&mut self) {
        let end = self.line_end_offset();
        if end > *self.cursor {
            let killed: String = self.text.drain(*self.cursor..end).collect();
            self.record_kill(killed);
        } else if *self.cursor < self.text.len() && self.text[*self.cursor..].starts_with('\n') {
            let pos = *self.cursor;
            let killed: String = self.text.drain(pos..=pos).collect();
            self.record_kill(killed);
        }
    }

    pub(crate) fn kill_word_left(&mut self) {
        let start = self.word_left_offset();
        if start < *self.cursor {
            let killed: String = self.text.drain(start..*self.cursor).collect();
            self.record_kill(killed);
            *self.cursor = start;
        }
    }

    pub(crate) fn kill_word_right(&mut self) {
        let end = self.word_right_offset();
        if end > *self.cursor {
            let killed: String = self.text.drain(*self.cursor..end).collect();
            self.record_kill(killed);
        }
    }

    pub(crate) fn yank(&mut self) {
        let Some(killed) = self.kill_buffer.as_deref() else {
            return;
        };
        if !killed.is_empty() {
            self.text.insert_str(*self.cursor, killed);
            *self.cursor += killed.len();
        }
    }

    fn record_kill(&mut self, killed: String) {
        if let Some(buf) = self.kill_buffer.as_deref_mut() {
            *buf = killed;
        }
    }

    fn line_start_offset(&self) -> usize {
        self.text[..*self.cursor]
            .rfind('\n')
            .map_or(0, |idx| idx + 1)
    }

    fn line_end_offset(&self) -> usize {
        self.text[*self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |rel| *self.cursor + rel)
    }

    fn word_left_offset(&self) -> usize {
        word_left_offset(self.text, *self.cursor)
    }

    fn word_right_offset(&self) -> usize {
        word_right_offset(self.text, *self.cursor)
    }
}

fn word_left_offset(text: &str, cursor: usize) -> usize {
    let before = &text[..cursor];
    let mut iter = before.char_indices().rev().peekable();
    while iter.peek().is_some_and(|&(_, ch)| !is_word_char(ch)) {
        iter.next();
    }
    let Some(&(idx, ch)) = iter.peek() else {
        return 0;
    };
    let mut start = idx + ch.len_utf8();
    for (idx, ch) in iter {
        if is_word_char(ch) {
            start = idx;
        } else {
            break;
        }
    }
    start
}

fn word_right_offset(text: &str, cursor: usize) -> usize {
    let after = &text[cursor..];
    let mut iter = after.char_indices().peekable();
    while iter.peek().is_some_and(|&(_, ch)| !is_word_char(ch)) {
        iter.next();
    }
    for (idx, ch) in iter {
        if !is_word_char(ch) {
            return cursor + idx;
        }
    }
    text.len()
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

#[cfg(test)]
mod tests;
