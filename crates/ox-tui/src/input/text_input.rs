//! UTF-8-safe readline text input buffer and cursor editing primitives.

use std::collections::VecDeque;

const MAX_UNDO_HISTORY: usize = 100;

/// Text buffer with a UTF-8 byte cursor, readline kill ring, and bounded undo / redo history.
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
    /// Returns the buffer contents.
    pub(crate) fn as_str(&self) -> &str {
        &self.text
    }

    /// Returns `true` when the buffer contains no characters.
    pub(crate) const fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Returns the cursor byte offset within [`Self::as_str`].
    pub(crate) const fn cursor(&self) -> usize {
        self.cursor
    }

    /// Returns the most recently killed text.
    #[cfg(test)]
    pub(crate) fn kill_buffer(&self) -> &str {
        &self.kill_buffer
    }

    /// Replaces the buffer contents, places the cursor at the end, and clears undo / redo history.
    pub(crate) fn set_text(&mut self, text: String) {
        self.cursor = text.len();
        self.text = text;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.coalesce_word_insert = false;
    }

    /// Takes the buffer contents, resetting the cursor to `0` and clearing undo / redo history.
    pub(crate) fn take_text(&mut self) -> String {
        self.cursor = 0;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.coalesce_word_insert = false;
        std::mem::take(&mut self.text)
    }

    /// Clears the buffer, resets the cursor to `0`, and records an undo snapshot if non-empty.
    #[cfg(test)]
    pub(crate) fn clear(&mut self) {
        if self.text.is_empty() {
            return;
        }
        self.push_undo_snapshot();
        self.coalesce_word_insert = false;
        self.text.clear();
        self.cursor = 0;
    }

    /// Restores the previous buffer and cursor snapshot, returning `true` when an edit was undone.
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

    /// Reapplies the most recently undone snapshot, returning `true` when an edit was redone.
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

    fn push_undo_entry(&mut self, entry: (String, usize)) {
        if self.undo_stack.len() >= MAX_UNDO_HISTORY {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(entry);
    }

    fn push_undo_snapshot(&mut self) {
        self.push_undo_entry((self.text.clone(), self.cursor));
        self.redo_stack.clear();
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

    /// Replaces `start..end` with `replacement` and moves the cursor to the end of the insertion.
    pub(crate) fn replace_range(&mut self, start: usize, end: usize, replacement: &str) {
        if start == end && replacement.is_empty() {
            return;
        }
        self.push_undo_snapshot();
        self.coalesce_word_insert = false;
        self.text.replace_range(start..end, replacement);
        self.cursor = start + replacement.len();
    }

    pub(crate) fn move_left(&mut self) {
        self.coalesce_word_insert = false;
        self.cursor_mut().move_left();
    }

    pub(crate) fn move_right(&mut self) {
        self.coalesce_word_insert = false;
        self.cursor_mut().move_right();
    }

    /// Moves the cursor up one line, preserving character column when possible.
    ///
    /// Returns `false` if the cursor is already on the first line.
    pub(crate) fn move_up(&mut self) -> bool {
        self.coalesce_word_insert = false;
        self.cursor_mut().move_up()
    }

    /// Moves the cursor down one line, preserving character column when possible.
    ///
    /// Returns `false` if the cursor is already on the last line.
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
}

/// Borrowed UTF-8-safe cursor editor over an existing `String` and byte offset.
pub(crate) struct TextCursor<'a> {
    text: &'a mut String,
    cursor: &'a mut usize,
    kill_buffer: Option<&'a mut String>,
}

impl<'a> TextCursor<'a> {
    /// Creates a cursor view without a kill buffer.
    pub(crate) const fn new(text: &'a mut String, cursor: &'a mut usize) -> Self {
        Self {
            text,
            cursor,
            kill_buffer: None,
        }
    }

    /// Creates a cursor view backed by `kill_buffer`.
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

    /// Inserts a single character at the cursor and advances the cursor.
    pub(crate) fn insert_char(&mut self, ch: char) {
        self.text.insert(*self.cursor, ch);
        *self.cursor += ch.len_utf8();
    }

    /// Inserts a string slice at the cursor and advances the cursor.
    pub(crate) fn insert_str(&mut self, s: &str) {
        self.text.insert_str(*self.cursor, s);
        *self.cursor += s.len();
    }

    /// Moves the cursor one character left.
    pub(crate) fn move_left(&mut self) {
        *self.cursor = self.text.floor_char_boundary(self.cursor.saturating_sub(1));
    }

    /// Moves the cursor one character right.
    pub(crate) fn move_right(&mut self) {
        *self.cursor = self.text.ceil_char_boundary(self.cursor.saturating_add(1));
    }

    /// Moves the cursor up one line, preserving character column when possible.
    ///
    /// Returns `false` when the cursor is already on the first line.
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

    /// Moves the cursor down one line, preserving character column when possible.
    ///
    /// Returns `false` when the cursor is already on the last line.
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

    /// Moves the cursor to the start of the buffer.
    pub(crate) const fn move_home(&mut self) {
        *self.cursor = 0;
    }

    /// Moves the cursor to the end of the buffer.
    pub(crate) const fn move_end(&mut self) {
        *self.cursor = self.text.len();
    }

    /// Moves the cursor to the start of the current line.
    pub(crate) fn move_line_start(&mut self) {
        *self.cursor = self.line_start_offset();
    }

    /// Moves the cursor to the end of the current line.
    pub(crate) fn move_line_end(&mut self) {
        *self.cursor = self.line_end_offset();
    }

    /// Moves the cursor to the start of the previous word.
    pub(crate) fn move_word_left(&mut self) {
        *self.cursor = self.word_left_offset();
    }

    /// Moves the cursor to the end of the next word.
    pub(crate) fn move_word_right(&mut self) {
        *self.cursor = self.word_right_offset();
    }

    /// Deletes the character immediately before the cursor.
    pub(crate) fn backspace(&mut self) {
        if *self.cursor == 0 {
            return;
        }
        let prev = self.text.floor_char_boundary(*self.cursor - 1);
        self.text.drain(prev..*self.cursor);
        *self.cursor = prev;
    }

    /// Deletes the character at the cursor.
    pub(crate) fn delete(&mut self) {
        if *self.cursor >= self.text.len() {
            return;
        }
        let next = self.text.ceil_char_boundary(*self.cursor + 1);
        self.text.drain(*self.cursor..next);
    }

    /// Kills text from the start of the current line up to the cursor.
    pub(crate) fn kill_to_line_start(&mut self) {
        let start = self.line_start_offset();
        if start < *self.cursor {
            let killed: String = self.text.drain(start..*self.cursor).collect();
            self.record_kill(killed);
            *self.cursor = start;
        }
    }

    /// Kills text from the cursor to the end of the current line, or the newline itself if already
    /// at the end of a line before `\n`.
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

    /// Kills the previous word up to the cursor.
    pub(crate) fn kill_word_left(&mut self) {
        let start = self.word_left_offset();
        if start < *self.cursor {
            let killed: String = self.text.drain(start..*self.cursor).collect();
            self.record_kill(killed);
            *self.cursor = start;
        }
    }

    /// Kills from the cursor to the end of the next word.
    pub(crate) fn kill_word_right(&mut self) {
        let end = self.word_right_offset();
        if end > *self.cursor {
            let killed: String = self.text.drain(*self.cursor..end).collect();
            self.record_kill(killed);
        }
    }

    /// Inserts the most recently killed text at the cursor.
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
        let before = &self.text[..*self.cursor];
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

    fn word_right_offset(&self) -> usize {
        let after = &self.text[*self.cursor..];
        let mut iter = after.char_indices().peekable();
        while iter.peek().is_some_and(|&(_, ch)| !is_word_char(ch)) {
            iter.next();
        }
        for (idx, ch) in iter {
            if !is_word_char(ch) {
                return *self.cursor + idx;
            }
        }
        self.text.len()
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

#[cfg(test)]
mod tests;
