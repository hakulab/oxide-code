//! Data-driven keymap resolving terminal key chords to semantic command IDs.

use std::collections::HashMap;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Normalized key chord used as a keymap lookup key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyChord {
    /// Key code.
    pub code: KeyCode,
    /// Active key modifiers.
    pub modifiers: KeyModifiers,
}

impl KeyChord {
    /// Creates a key chord with explicit code and modifiers.
    pub const fn new(code: KeyCode, modifiers: KeyModifiers) -> Self {
        Self { code, modifiers }
    }

    /// Creates a plain key chord with no modifiers.
    pub const fn plain(code: KeyCode) -> Self {
        Self::new(code, KeyModifiers::NONE)
    }

    /// Creates a `Ctrl+<char>` key chord.
    pub const fn ctrl(ch: char) -> Self {
        Self::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
    }

    /// Creates an `Alt+<char>` key chord.
    pub const fn alt(ch: char) -> Self {
        Self::new(KeyCode::Char(ch), KeyModifiers::ALT)
    }
}

impl From<&KeyEvent> for KeyChord {
    fn from(event: &KeyEvent) -> Self {
        Self {
            code: event.code,
            modifiers: event.modifiers,
        }
    }
}

/// Semantic TUI command triggered by a [`KeyChord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandId {
    /// Exit the TUI unconditionally.
    Quit,
    /// Exit the TUI when the input buffer is empty.
    QuitIfEmpty,
    /// Dismiss an active overlay (or reserve for future generation interrupt).
    DismissOverlay,
    /// Toggle expanded / collapsed tool call details.
    ToggleExpand,
    /// Redraw the terminal and hide earlier turns while preserving history.
    ClearScreen,
    /// Submit the current input buffer or slash command.
    Submit,
    /// Insert a literal newline in the input buffer.
    InsertNewline,
    /// Delete the character before the cursor.
    Backspace,
    /// Delete the character at the cursor.
    Delete,
    /// Move the input cursor one character left.
    MoveCursorLeft,
    /// Move the input cursor one character right.
    MoveCursorRight,
    /// Move the input cursor to the start of the buffer.
    MoveCursorHome,
    /// Move the input cursor to the end of the buffer.
    MoveCursorEnd,
    /// Move the input cursor to the start of the current line.
    MoveLineStart,
    /// Move the input cursor to the end of the current line.
    MoveLineEnd,
    /// Move the input cursor one word left.
    MoveWordLeft,
    /// Move the input cursor one word right.
    MoveWordRight,
    /// Kill text from the start of the current line to the cursor.
    KillToLineStart,
    /// Kill text from the cursor to the end of the current line.
    KillToLineEnd,
    /// Kill the word before the cursor.
    KillWordLeft,
    /// Kill the word after the cursor.
    KillWordRight,
    /// Yank the most recently killed text at the cursor.
    Yank,
    /// Recall the previous prompt from session history.
    HistoryPrev,
    /// Recall the next prompt from session history.
    HistoryNext,
    /// Open interactive reverse search over session prompt history.
    ReverseSearch,
    /// Open the current input buffer in an external editor.
    OpenEditor,
    /// Scroll transcript up by one line.
    ScrollUp,
    /// Scroll transcript down by one line.
    ScrollDown,
    /// Scroll transcript up by one page.
    PageUp,
    /// Scroll transcript down by one page.
    PageDown,
}

/// Configurable mapping from [`KeyChord`] to [`CommandId`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keymap {
    bindings: HashMap<KeyChord, CommandId>,
}

impl Default for Keymap {
    fn default() -> Self {
        let mut bindings = HashMap::new();

        // Cursor: character
        bindings.insert(KeyChord::plain(KeyCode::Left), CommandId::MoveCursorLeft);
        bindings.insert(KeyChord::plain(KeyCode::Right), CommandId::MoveCursorRight);

        // Cursor: word
        bindings.insert(
            KeyChord::new(KeyCode::Left, KeyModifiers::ALT),
            CommandId::MoveWordLeft,
        );
        bindings.insert(
            KeyChord::new(KeyCode::Left, KeyModifiers::CONTROL),
            CommandId::MoveWordLeft,
        );
        bindings.insert(
            KeyChord::new(KeyCode::Right, KeyModifiers::ALT),
            CommandId::MoveWordRight,
        );
        bindings.insert(
            KeyChord::new(KeyCode::Right, KeyModifiers::CONTROL),
            CommandId::MoveWordRight,
        );

        // Cursor: line and buffer
        bindings.insert(KeyChord::plain(KeyCode::Home), CommandId::MoveLineStart);
        bindings.insert(
            KeyChord::new(KeyCode::Left, KeyModifiers::SUPER),
            CommandId::MoveLineStart,
        );
        bindings.insert(KeyChord::ctrl('a'), CommandId::MoveLineStart);
        bindings.insert(KeyChord::plain(KeyCode::End), CommandId::MoveLineEnd);
        bindings.insert(
            KeyChord::new(KeyCode::Right, KeyModifiers::SUPER),
            CommandId::MoveLineEnd,
        );
        bindings.insert(KeyChord::ctrl('e'), CommandId::MoveLineEnd);
        bindings.insert(
            KeyChord::new(KeyCode::Home, KeyModifiers::CONTROL),
            CommandId::MoveCursorHome,
        );
        bindings.insert(
            KeyChord::new(KeyCode::Up, KeyModifiers::SUPER),
            CommandId::MoveCursorHome,
        );
        bindings.insert(
            KeyChord::new(KeyCode::End, KeyModifiers::CONTROL),
            CommandId::MoveCursorEnd,
        );
        bindings.insert(
            KeyChord::new(KeyCode::Down, KeyModifiers::SUPER),
            CommandId::MoveCursorEnd,
        );

        // Deletion and yank
        bindings.insert(KeyChord::plain(KeyCode::Backspace), CommandId::Backspace);
        bindings.insert(KeyChord::plain(KeyCode::Delete), CommandId::Delete);
        bindings.insert(
            KeyChord::new(KeyCode::Backspace, KeyModifiers::ALT),
            CommandId::KillWordLeft,
        );
        bindings.insert(
            KeyChord::new(KeyCode::Backspace, KeyModifiers::CONTROL),
            CommandId::KillWordLeft,
        );
        bindings.insert(KeyChord::ctrl('w'), CommandId::KillWordLeft);
        bindings.insert(
            KeyChord::new(KeyCode::Delete, KeyModifiers::ALT),
            CommandId::KillWordRight,
        );
        bindings.insert(
            KeyChord::new(KeyCode::Delete, KeyModifiers::CONTROL),
            CommandId::KillWordRight,
        );
        bindings.insert(
            KeyChord::new(KeyCode::Backspace, KeyModifiers::SUPER),
            CommandId::KillToLineStart,
        );
        bindings.insert(KeyChord::ctrl('u'), CommandId::KillToLineStart);
        bindings.insert(KeyChord::ctrl('k'), CommandId::KillToLineEnd);
        bindings.insert(KeyChord::ctrl('y'), CommandId::Yank);

        // History and search
        bindings.insert(KeyChord::ctrl('p'), CommandId::HistoryPrev);
        bindings.insert(KeyChord::ctrl('n'), CommandId::HistoryNext);
        bindings.insert(KeyChord::ctrl('r'), CommandId::ReverseSearch);

        // Submit and newline
        bindings.insert(KeyChord::plain(KeyCode::Enter), CommandId::Submit);
        bindings.insert(
            KeyChord::new(KeyCode::Enter, KeyModifiers::SHIFT),
            CommandId::InsertNewline,
        );
        bindings.insert(
            KeyChord::new(KeyCode::Enter, KeyModifiers::ALT),
            CommandId::InsertNewline,
        );
        bindings.insert(KeyChord::ctrl('j'), CommandId::InsertNewline);

        // Transcript scroll
        bindings.insert(KeyChord::plain(KeyCode::Up), CommandId::ScrollUp);
        bindings.insert(KeyChord::plain(KeyCode::Down), CommandId::ScrollDown);
        bindings.insert(KeyChord::plain(KeyCode::PageUp), CommandId::PageUp);
        bindings.insert(KeyChord::plain(KeyCode::PageDown), CommandId::PageDown);

        // Session and app
        bindings.insert(KeyChord::ctrl('g'), CommandId::OpenEditor);
        bindings.insert(KeyChord::ctrl('l'), CommandId::ClearScreen);
        bindings.insert(KeyChord::ctrl('o'), CommandId::ToggleExpand);
        bindings.insert(KeyChord::plain(KeyCode::Esc), CommandId::DismissOverlay);
        bindings.insert(KeyChord::ctrl('c'), CommandId::Quit);
        bindings.insert(KeyChord::ctrl('d'), CommandId::QuitIfEmpty);

        Self { bindings }
    }
}

impl Keymap {
    /// Binds or overrides `chord` to trigger `command`.
    pub fn bind(&mut self, chord: KeyChord, command: CommandId) {
        self.bindings.insert(chord, command);
    }

    /// Removes any binding for `chord`.
    pub fn unbind(&mut self, chord: &KeyChord) {
        self.bindings.remove(chord);
    }

    /// Resolves a terminal [`KeyEvent`] to its bound [`CommandId`], if any.
    pub fn resolve(&self, key: &KeyEvent) -> Option<CommandId> {
        self.bindings.get(&KeyChord::from(key)).copied()
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::{CommandId, KeyChord, Keymap};

    #[test]
    fn default_keymap_maps_core_bindings_and_reserves_esc() {
        let keymap = Keymap::default();

        assert_eq!(
            keymap.resolve(&KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(CommandId::Quit)
        );
        assert_eq!(
            keymap.resolve(&KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            Some(CommandId::QuitIfEmpty)
        );
        assert_eq!(
            keymap.resolve(&KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL)),
            Some(CommandId::ClearScreen)
        );
        assert_eq!(
            keymap.resolve(&KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)),
            Some(CommandId::ToggleExpand)
        );
        assert_eq!(
            keymap.resolve(&KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Some(CommandId::DismissOverlay)
        );
    }

    #[test]
    fn bind_and_unbind_override_defaults() {
        let mut keymap = Keymap::default();
        let chord = KeyChord::ctrl('q');
        keymap.bind(chord, CommandId::Quit);
        assert_eq!(
            keymap.resolve(&KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)),
            Some(CommandId::Quit)
        );

        keymap.unbind(&chord);
        assert_eq!(
            keymap.resolve(&KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)),
            None
        );
    }

    #[test]
    fn default_keymap_maps_modern_editing_history_and_editor_chords() {
        let keymap = Keymap::default();
        let expected = [
            (KeyChord::plain(KeyCode::Left), CommandId::MoveCursorLeft),
            (KeyChord::plain(KeyCode::Right), CommandId::MoveCursorRight),
            (
                KeyChord::new(KeyCode::Left, KeyModifiers::ALT),
                CommandId::MoveWordLeft,
            ),
            (
                KeyChord::new(KeyCode::Left, KeyModifiers::CONTROL),
                CommandId::MoveWordLeft,
            ),
            (
                KeyChord::new(KeyCode::Right, KeyModifiers::ALT),
                CommandId::MoveWordRight,
            ),
            (
                KeyChord::new(KeyCode::Right, KeyModifiers::CONTROL),
                CommandId::MoveWordRight,
            ),
            (KeyChord::plain(KeyCode::Home), CommandId::MoveLineStart),
            (
                KeyChord::new(KeyCode::Left, KeyModifiers::SUPER),
                CommandId::MoveLineStart,
            ),
            (KeyChord::ctrl('a'), CommandId::MoveLineStart),
            (KeyChord::plain(KeyCode::End), CommandId::MoveLineEnd),
            (
                KeyChord::new(KeyCode::Right, KeyModifiers::SUPER),
                CommandId::MoveLineEnd,
            ),
            (KeyChord::ctrl('e'), CommandId::MoveLineEnd),
            (
                KeyChord::new(KeyCode::Home, KeyModifiers::CONTROL),
                CommandId::MoveCursorHome,
            ),
            (
                KeyChord::new(KeyCode::Up, KeyModifiers::SUPER),
                CommandId::MoveCursorHome,
            ),
            (
                KeyChord::new(KeyCode::End, KeyModifiers::CONTROL),
                CommandId::MoveCursorEnd,
            ),
            (
                KeyChord::new(KeyCode::Down, KeyModifiers::SUPER),
                CommandId::MoveCursorEnd,
            ),
            (
                KeyChord::new(KeyCode::Backspace, KeyModifiers::ALT),
                CommandId::KillWordLeft,
            ),
            (
                KeyChord::new(KeyCode::Backspace, KeyModifiers::CONTROL),
                CommandId::KillWordLeft,
            ),
            (KeyChord::ctrl('w'), CommandId::KillWordLeft),
            (
                KeyChord::new(KeyCode::Delete, KeyModifiers::ALT),
                CommandId::KillWordRight,
            ),
            (
                KeyChord::new(KeyCode::Delete, KeyModifiers::CONTROL),
                CommandId::KillWordRight,
            ),
            (
                KeyChord::new(KeyCode::Backspace, KeyModifiers::SUPER),
                CommandId::KillToLineStart,
            ),
            (KeyChord::ctrl('u'), CommandId::KillToLineStart),
            (KeyChord::ctrl('k'), CommandId::KillToLineEnd),
            (KeyChord::ctrl('y'), CommandId::Yank),
            (KeyChord::ctrl('p'), CommandId::HistoryPrev),
            (KeyChord::ctrl('n'), CommandId::HistoryNext),
            (KeyChord::ctrl('r'), CommandId::ReverseSearch),
            (KeyChord::ctrl('j'), CommandId::InsertNewline),
            (KeyChord::ctrl('g'), CommandId::OpenEditor),
        ];

        for (chord, command) in expected {
            assert_eq!(
                keymap.resolve(&KeyEvent::new(chord.code, chord.modifiers)),
                Some(command),
                "expected {chord:?} -> {command:?}"
            );
        }

        for removed in [
            KeyChord::ctrl('b'),
            KeyChord::ctrl('f'),
            KeyChord::ctrl('h'),
            KeyChord::alt('b'),
            KeyChord::alt('f'),
            KeyChord::alt('d'),
        ] {
            assert_eq!(
                keymap.resolve(&KeyEvent::new(removed.code, removed.modifiers)),
                None,
                "expected {removed:?} to be unbound"
            );
        }
    }
}
