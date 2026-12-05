//! UTF-8-safe readline text input buffer and cursor editing primitives.

use std::collections::VecDeque;

const MAX_UNDO_HISTORY: usize = 100;

/// Mutable text buffer with a UTF-8 byte cursor, readline kill ring, and bounded undo/redo history.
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

    /// Replaces the buffer contents, places the cursor at the end, and clears undo/redo history.
    pub(crate) fn set_text(&mut self, text: String) {
        self.cursor = text.len();
        self.text = text;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.coalesce_word_insert = false;
    }

    /// Takes the buffer contents, resetting the cursor to `0` and clearing undo/redo history.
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
            .char_indices()
            .rev()
            .find(|&(_, ch)| ch == '\n')
            .map_or(0, |(idx, _)| idx + 1);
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
        let Some(killed) = self.kill_buffer.as_deref().cloned() else {
            return;
        };
        if !killed.is_empty() {
            self.insert_str(&killed);
        }
    }

    fn record_kill(&mut self, killed: String) {
        if let Some(buf) = self.kill_buffer.as_deref_mut() {
            *buf = killed;
        }
    }

    fn line_start_offset(&self) -> usize {
        self.text[..*self.cursor]
            .char_indices()
            .rev()
            .find(|&(_, ch)| ch == '\n')
            .map_or(0, |(idx, _)| idx + 1)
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
mod tests {
    use super::{TextCursor, TextInput};

    #[test]
    fn basic_insert_move_and_delete_are_utf8_safe() {
        let mut input = TextInput::default();
        input.insert_str("aé🦀b");
        assert_eq!(input.as_str(), "aé🦀b");
        assert_eq!(input.cursor(), "aé🦀b".len());

        input.move_left();
        input.move_left();
        input.backspace();
        assert_eq!(input.as_str(), "a🦀b");

        input.delete();
        assert_eq!(input.as_str(), "ab");

        input.move_home();
        input.move_right();
        input.insert_char('X');
        assert_eq!(input.as_str(), "aXb");

        input.move_end();
        assert_eq!(input.cursor(), 3);
    }

    #[test]
    fn line_and_word_navigation_handles_multiline_text() {
        let mut input = TextInput::default();
        input.set_text("hello world\nfoo_bar baz".into());
        input.move_line_start();
        assert_eq!(input.cursor(), "hello world\n".len());

        input.move_word_right();
        assert_eq!(input.cursor(), "hello world\nfoo_bar".len());

        input.move_line_end();
        assert_eq!(input.cursor(), input.as_str().len());

        input.move_word_left();
        assert_eq!(input.cursor(), "hello world\nfoo_bar ".len());
    }

    #[test]
    fn kill_and_yank_operations_update_kill_buffer() {
        let mut input = TextInput::default();
        input.set_text("one two\nthree".into());
        input.move_home();
        input.move_word_right();
        input.kill_to_line_end();
        assert_eq!(input.as_str(), "one\nthree");
        assert_eq!(input.kill_buffer(), " two");

        // At line end before `\n`, kill_to_line_end drains `\n`.
        input.kill_to_line_end();
        assert_eq!(input.as_str(), "onethree");
        assert_eq!(input.kill_buffer(), "\n");

        input.move_end();
        input.kill_word_left();
        assert_eq!(input.as_str(), "");
        assert_eq!(input.kill_buffer(), "onethree");

        input.yank();
        assert_eq!(input.as_str(), "onethree");

        input.move_home();
        input.kill_word_right();
        assert_eq!(input.as_str(), "");
        assert_eq!(input.kill_buffer(), "onethree");

        input.insert_str("abc def");
        input.kill_to_line_start();
        assert_eq!(input.as_str(), "");
        assert_eq!(input.kill_buffer(), "abc def");
    }

    #[test]
    fn text_cursor_without_kill_buffer_edits_in_place() {
        let mut value = "hello world".to_owned();
        let mut cursor = value.len();
        let mut editor = TextCursor::new(&mut value, &mut cursor);
        editor.kill_word_left();
        editor.yank();
        assert_eq!(value, "hello ");
        assert_eq!(cursor, 6);
    }

    #[test]
    fn multiline_line_start_end_differs_from_buffer_home_end() {
        let mut input = TextInput::default();
        input.set_text("first\nsecond line\nthird".into());

        // Place cursor inside the middle line.
        input.move_home();
        for _ in 0..9 {
            input.move_right();
        }
        assert_eq!(input.cursor(), "first\nsec".len());

        // Line start and end stay on the second line.
        input.move_line_start();
        assert_eq!(input.cursor(), "first\n".len());
        input.move_line_end();
        assert_eq!(input.cursor(), "first\nsecond line".len());

        // Buffer home and end jump to the full buffer boundaries.
        input.move_home();
        assert_eq!(input.cursor(), 0);
        input.move_end();
        assert_eq!(input.cursor(), input.as_str().len());
    }

    #[test]
    fn utf8_multibyte_chars_work_across_move_word_delete_kill_and_yank() {
        let mut input = TextInput::default();
        input.set_text("café 中文 🦀🚀 end".into());

        // Move word left over ASCII, emoji (non-alphanumeric), CJK, and accented word.
        input.move_word_left();
        assert_eq!(input.cursor(), "café 中文 🦀🚀 ".len());
        input.move_word_left();
        assert_eq!(input.cursor(), "café ".len());
        input.move_word_left();
        assert_eq!(input.cursor(), 0);

        // Move word right over accented word and CJK.
        input.move_word_right();
        assert_eq!(input.cursor(), "café".len());
        input.move_word_right();
        assert_eq!(input.cursor(), "café 中文".len());

        // Backspace and delete on multi-byte characters.
        input.backspace();
        assert_eq!(input.as_str(), "café 中 🦀🚀 end");
        input.move_right();
        input.delete();
        assert_eq!(input.as_str(), "café 中 🚀 end");

        // Kill word right over emoji and ASCII word, then yank back.
        input.kill_word_right();
        assert_eq!(input.as_str(), "café 中 ");
        assert_eq!(input.kill_buffer(), "🚀 end");
        input.yank();
        assert_eq!(input.as_str(), "café 中 🚀 end");

        // Kill to line start and yank.
        input.move_line_start();
        input.move_word_right();
        input.kill_to_line_start();
        assert_eq!(input.as_str(), " 中 🚀 end");
        assert_eq!(input.kill_buffer(), "café");
        input.yank();
        assert_eq!(input.as_str(), "café 中 🚀 end");

        // Kill word left when only non-word chars precede cursor returns to 0.
        input.set_text("  🦀".into());
        input.kill_word_left();
        assert_eq!(input.as_str(), "");
        assert_eq!(input.kill_buffer(), "  🦀");
    }

    #[test]
    fn kill_and_delete_edge_cases_at_boundaries_are_no_ops() {
        let mut input = TextInput::default();
        input.set_text("a_one\n_two".into());

        // Mid-line kill_to_line_end stops before `\n`.
        input.move_home();
        input.move_right();
        input.kill_to_line_end();
        assert_eq!(input.as_str(), "a\n_two");
        assert_eq!(input.kill_buffer(), "_one");

        // At `\n`, kill_to_line_end drains `\n`.
        input.kill_to_line_end();
        assert_eq!(input.as_str(), "a_two");
        assert_eq!(input.kill_buffer(), "\n");

        // At EOF, kill_to_line_end, delete, and kill_word_right are no-ops.
        input.move_end();
        input.kill_to_line_end();
        input.delete();
        input.kill_word_right();
        assert_eq!(input.as_str(), "a_two");
        assert_eq!(input.kill_buffer(), "\n");

        // At buffer start, backspace, kill_to_line_start, and kill_word_left are no-ops.
        input.move_home();
        input.backspace();
        input.kill_to_line_start();
        input.kill_word_left();
        assert_eq!(input.as_str(), "a_two");
        assert_eq!(input.kill_buffer(), "\n");

        // Yank with empty kill buffer is a no-op.
        let mut fresh = TextInput::default();
        fresh.yank();
        assert_eq!(fresh.as_str(), "");
    }

    #[test]
    fn move_up_and_move_down_navigate_multiline_lines_and_preserve_column() {
        let mut input = TextInput::default();
        assert!(!input.move_up());
        assert!(!input.move_down());

        input.set_text("single line".into());
        assert!(!input.move_up());
        assert!(!input.move_down());

        input.set_text("café line\nhi\n中文🚀 end\n".into());
        assert!(!input.move_down());
        assert!(input.move_up());
        assert_eq!(input.cursor(), "café line\nhi\n".len());

        for _ in 0..3 {
            input.move_right();
        }
        assert_eq!(input.cursor(), "café line\nhi\n中文🚀".len());

        assert!(input.move_up());
        assert_eq!(input.cursor(), "café line\nhi".len());

        assert!(input.move_up());
        assert_eq!(input.cursor(), "ca".len());
        assert!(!input.move_up());

        assert!(input.move_down());
        assert_eq!(input.cursor(), "café line\nhi".len());
        assert!(input.move_down());
        assert_eq!(input.cursor(), "café line\nhi\n中文".len());
        assert!(input.move_down());
        assert_eq!(input.cursor(), input.as_str().len());
        assert!(!input.move_down());
    }

    #[test]
    fn undo_and_redo_roundtrip_word_coalescing_and_edit_invalidation() {
        let mut input = TextInput::default();
        assert!(!input.undo());
        assert!(!input.redo());

        for ch in "hello world".chars() {
            input.insert_char(ch);
        }
        assert_eq!(input.as_str(), "hello world");

        assert!(input.undo());
        assert_eq!(input.as_str(), "hello ");
        assert_eq!(input.cursor(), 6);

        assert!(input.undo());
        assert_eq!(input.as_str(), "hello");
        assert_eq!(input.cursor(), 5);

        assert!(input.undo());
        assert_eq!(input.as_str(), "");
        assert_eq!(input.cursor(), 0);
        assert!(!input.undo());

        assert!(input.redo());
        assert_eq!(input.as_str(), "hello");
        assert!(input.redo());
        assert_eq!(input.as_str(), "hello ");
        assert!(input.redo());
        assert_eq!(input.as_str(), "hello world");
        assert_eq!(input.cursor(), 11);
        assert!(!input.redo());

        input.move_word_left();
        input.insert_char('2');
        assert_eq!(input.as_str(), "hello 2world");
        assert!(input.undo());
        assert_eq!(input.as_str(), "hello world");
        assert_eq!(input.cursor(), 6);

        input.insert_char('!');
        assert_eq!(input.as_str(), "hello !world");
        assert!(!input.redo());
    }

    #[test]
    fn undo_covers_destructive_edits_kill_yank_replace_clear_and_noops() {
        let mut input = TextInput::default();
        input.insert_str("one two\ncats");
        assert_eq!(input.as_str(), "one two\ncats");

        input.backspace();
        assert_eq!(input.as_str(), "one two\ncat");
        input.move_home();
        input.delete();
        assert_eq!(input.as_str(), "ne two\ncat");
        input.kill_word_right();
        assert_eq!(input.as_str(), " two\ncat");
        input.kill_to_line_end();
        assert_eq!(input.as_str(), "\ncat");
        input.yank();
        assert_eq!(input.as_str(), " two\ncat");
        input.move_end();
        input.kill_word_left();
        assert_eq!(input.as_str(), " two\n");
        input.kill_to_line_start();
        assert_eq!(input.as_str(), " two\n");
        input.replace_range(1, 4, "SIX");
        assert_eq!(input.as_str(), " SIX\n");
        input.clear();
        assert_eq!(input.as_str(), "");
        input.clear();

        let expected = [
            " SIX\n",
            " two\n",
            " two\ncat",
            "\ncat",
            " two\ncat",
            "ne two\ncat",
            "one two\ncat",
            "one two\ncats",
            "",
        ];
        for state in expected {
            assert!(input.undo(), "expected undo to restore {state:?}");
            assert_eq!(input.as_str(), state);
        }
        assert!(!input.undo());

        input.backspace();
        input.kill_to_line_start();
        input.kill_word_left();
        input.insert_str("");
        assert!(input.redo());
        assert_eq!(input.as_str(), "one two\ncats");
    }

    #[test]
    fn undo_history_is_bounded_and_cleared_on_set_and_take_text() {
        let mut input = TextInput::default();
        for i in 0..120 {
            input.insert_str(&format!("{i} "));
        }
        let mut undone = 0;
        while input.undo() {
            undone += 1;
        }
        assert_eq!(undone, super::MAX_UNDO_HISTORY);

        input.set_text("reset".into());
        assert!(!input.undo());
        assert!(!input.redo());

        input.insert_char('!');
        assert_eq!(input.take_text(), "reset!");
        assert!(!input.undo());
        assert!(!input.redo());
    }
}
