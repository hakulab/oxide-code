//! Data-driven keymap resolving terminal key chords to semantic command IDs.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::config::KeybindingsConfig;

/// Errors produced while parsing or applying keybinding configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeymapError {
    /// An action name in `[keybindings]` does not match any known [`CommandId`].
    UnknownAction(String),
    /// A key chord string could not be parsed.
    InvalidChord {
        /// Original chord string from configuration.
        chord: String,
        /// Human-readable reason the chord was rejected.
        reason: &'static str,
    },
}

impl fmt::Display for KeymapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownAction(action) => write!(f, "unknown keybinding action `{action}`"),
            Self::InvalidChord { chord, reason } => {
                write!(f, "invalid key chord `{chord}`: {reason}")
            }
        }
    }
}

impl std::error::Error for KeymapError {}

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
    ///
    /// ASCII alphabetic character keys are normalized to lowercase when modifiers are non-empty.
    pub const fn new(code: KeyCode, modifiers: KeyModifiers) -> Self {
        let code = match code {
            KeyCode::Char(ch) if !modifiers.is_empty() && ch.is_ascii_alphabetic() => {
                KeyCode::Char(ch.to_ascii_lowercase())
            }
            other => other,
        };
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
        Self::new(event.code, event.modifiers)
    }
}

impl FromStr for KeyChord {
    type Err = KeymapError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(KeymapError::InvalidChord {
                chord: input.to_owned(),
                reason: "empty key chord",
            });
        }

        let mut parts: Vec<&str> = trimmed.split('+').collect();
        let key_token = parts.pop().unwrap_or_default();
        let modifier_tokens = parts;

        let mut modifiers = KeyModifiers::NONE;
        for token in modifier_tokens {
            let normalized = token.trim().to_ascii_lowercase();
            match normalized.as_str() {
                "ctrl" | "control" => modifiers |= KeyModifiers::CONTROL,
                "alt" | "opt" | "option" | "meta" => modifiers |= KeyModifiers::ALT,
                "shift" => modifiers |= KeyModifiers::SHIFT,
                "super" | "cmd" | "command" | "win" => modifiers |= KeyModifiers::SUPER,
                "" => {
                    return Err(KeymapError::InvalidChord {
                        chord: input.to_owned(),
                        reason: "empty modifier token",
                    });
                }
                _ => {
                    return Err(KeymapError::InvalidChord {
                        chord: input.to_owned(),
                        reason: "unknown modifier",
                    });
                }
            }
        }

        let key_trimmed = key_token.trim();
        if key_trimmed.is_empty() {
            return Err(KeymapError::InvalidChord {
                chord: input.to_owned(),
                reason: "missing key name",
            });
        }

        let code =
            parse_key_code(key_trimmed, modifiers).ok_or_else(|| KeymapError::InvalidChord {
                chord: input.to_owned(),
                reason: "unknown key name",
            })?;

        Ok(Self { code, modifiers })
    }
}

fn parse_key_code(token: &str, modifiers: KeyModifiers) -> Option<KeyCode> {
    let lower = token.to_ascii_lowercase();
    match lower.as_str() {
        "enter" | "return" => return Some(KeyCode::Enter),
        "esc" | "escape" => return Some(KeyCode::Esc),
        "tab" => return Some(KeyCode::Tab),
        "backtab" => return Some(KeyCode::BackTab),
        "backspace" | "bs" => return Some(KeyCode::Backspace),
        "delete" | "del" => return Some(KeyCode::Delete),
        "insert" | "ins" => return Some(KeyCode::Insert),
        "home" => return Some(KeyCode::Home),
        "end" => return Some(KeyCode::End),
        "pageup" => return Some(KeyCode::PageUp),
        "pagedown" => return Some(KeyCode::PageDown),
        "up" => return Some(KeyCode::Up),
        "down" => return Some(KeyCode::Down),
        "left" => return Some(KeyCode::Left),
        "right" => return Some(KeyCode::Right),
        "space" => return Some(KeyCode::Char(' ')),
        "plus" => return Some(KeyCode::Char('+')),
        _ => {}
    }

    if let Some(rest) = lower.strip_prefix('f')
        && let Ok(num) = rest.parse::<u8>()
        && (1..=12).contains(&num)
    {
        return Some(KeyCode::F(num));
    }

    let mut chars = token.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }

    let normalized = if !modifiers.is_empty() && ch.is_ascii_alphabetic() {
        ch.to_ascii_lowercase()
    } else {
        ch
    };
    Some(KeyCode::Char(normalized))
}

impl fmt::Display for KeyChord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.modifiers.contains(KeyModifiers::CONTROL) {
            f.write_str("Ctrl+")?;
        }
        if self.modifiers.contains(KeyModifiers::ALT) {
            f.write_str("Alt+")?;
        }
        if self.modifiers.contains(KeyModifiers::SHIFT) {
            f.write_str("Shift+")?;
        }
        if self.modifiers.contains(KeyModifiers::SUPER) {
            f.write_str("Cmd+")?;
        }

        match self.code {
            KeyCode::Enter => f.write_str("Enter"),
            KeyCode::Esc => f.write_str("Esc"),
            KeyCode::Tab => f.write_str("Tab"),
            KeyCode::BackTab => f.write_str("BackTab"),
            KeyCode::Backspace => f.write_str("Backspace"),
            KeyCode::Delete => f.write_str("Delete"),
            KeyCode::Insert => f.write_str("Insert"),
            KeyCode::Home => f.write_str("Home"),
            KeyCode::End => f.write_str("End"),
            KeyCode::PageUp => f.write_str("PageUp"),
            KeyCode::PageDown => f.write_str("PageDown"),
            KeyCode::Up => f.write_str("Up"),
            KeyCode::Down => f.write_str("Down"),
            KeyCode::Left => f.write_str("Left"),
            KeyCode::Right => f.write_str("Right"),
            KeyCode::F(n) => write!(f, "F{n}"),
            KeyCode::Char(' ') => f.write_str("Space"),
            KeyCode::Char('+') => f.write_str("Plus"),
            KeyCode::Char(ch) if !self.modifiers.is_empty() && ch.is_ascii_alphabetic() => {
                write!(f, "{}", ch.to_ascii_uppercase())
            }
            KeyCode::Char(ch) => write!(f, "{ch}"),
            other => write!(f, "{other:?}"),
        }
    }
}

/// Ordered sequence of one or more [`KeyChord`]s used as a keymap lookup key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct KeySequence(Vec<KeyChord>);

impl KeySequence {
    /// Creates a single-chord sequence.
    #[must_use]
    pub fn single(chord: KeyChord) -> Self {
        Self(vec![chord])
    }

    /// Creates a sequence from a list of chords.
    #[must_use]
    pub const fn from_chords(chords: Vec<KeyChord>) -> Self {
        Self(chords)
    }

    /// Returns the ordered chords in this sequence.
    #[must_use]
    pub fn chords(&self) -> &[KeyChord] {
        &self.0
    }

    /// Returns the number of chords in this sequence.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns `true` when this sequence contains no chords.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<KeyChord> for KeySequence {
    fn from(chord: KeyChord) -> Self {
        Self::single(chord)
    }
}

impl FromStr for KeySequence {
    type Err = KeymapError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let mut chords = Vec::new();
        for token in input.split_ascii_whitespace() {
            chords.push(token.parse::<KeyChord>()?);
        }
        if chords.is_empty() {
            return Err(KeymapError::InvalidChord {
                chord: input.to_owned(),
                reason: "empty key sequence",
            });
        }
        Ok(Self(chords))
    }
}

impl fmt::Display for KeySequence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (idx, chord) in self.0.iter().enumerate() {
            if idx > 0 {
                f.write_str(" ")?;
            }
            write!(f, "{chord}")?;
        }
        Ok(())
    }
}

/// Result of resolving a candidate [`KeyChord`] slice against a [`Keymap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyMatch {
    /// Exact match with no longer sequence sharing this prefix.
    Exact(CommandId),
    /// Exact match that is also a strict prefix of one or more longer sequences.
    ExactAndPrefix(CommandId),
    /// Strict prefix of one or more longer sequences with no exact match.
    Prefix,
    /// Neither an exact match nor a prefix of any bound sequence.
    None,
}

/// Semantic TUI command triggered by a [`KeyChord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandId {
    /// Move the input cursor one character left.
    MoveCursorLeft,
    /// Move the input cursor one character right.
    MoveCursorRight,
    /// Move the input cursor one word left.
    MoveWordLeft,
    /// Move the input cursor one word right.
    MoveWordRight,
    /// Move the input cursor to the start of the current line.
    MoveLineStart,
    /// Move the input cursor to the end of the current line.
    MoveLineEnd,
    /// Move the input cursor to the start of the buffer.
    MoveCursorHome,
    /// Move the input cursor to the end of the buffer.
    MoveCursorEnd,
    /// Submit the current input buffer or slash command.
    Submit,
    /// Interrupt the active agent turn and inject the current input as steering.
    SteerInterrupt,
    /// Insert a literal newline in the input buffer.
    InsertNewline,
    /// Delete the character before the cursor.
    Backspace,
    /// Delete the character at the cursor.
    Delete,
    /// Kill the word before the cursor.
    KillWordLeft,
    /// Kill the word after the cursor.
    KillWordRight,
    /// Kill text from the start of the current line to the cursor.
    KillToLineStart,
    /// Kill text from the cursor to the end of the current line.
    KillToLineEnd,
    /// Yank the most recently killed text at the cursor.
    Yank,
    /// Recall the previous prompt from session history.
    HistoryPrev,
    /// Recall the next prompt from session history.
    HistoryNext,
    /// Open interactive reverse search over session prompt history.
    ReverseSearch,
    /// Scroll transcript up by one line.
    ScrollUp,
    /// Scroll transcript down by one line.
    ScrollDown,
    /// Scroll transcript up by one page.
    PageUp,
    /// Scroll transcript down by one page.
    PageDown,
    /// Open the searchable command palette overlay.
    OpenPalette,
    /// Open the current input buffer in an external editor.
    OpenEditor,
    /// Open the interactive conversation rewind picker.
    OpenRewind,
    /// Redraw the terminal and hide earlier turns while preserving history.
    ClearScreen,
    /// Toggle expanded / collapsed tool call details.
    ToggleExpand,
    /// Dismiss an active overlay (or reserve for future generation interrupt).
    DismissOverlay,
    /// Exit the TUI unconditionally.
    Quit,
    /// Exit the TUI when the input buffer is empty.
    QuitIfEmpty,
}

impl CommandId {
    /// All supported [`CommandId`] variants in semantic display order.
    pub const ALL: &[Self] = &[
        Self::MoveCursorLeft,
        Self::MoveCursorRight,
        Self::MoveWordLeft,
        Self::MoveWordRight,
        Self::MoveLineStart,
        Self::MoveLineEnd,
        Self::MoveCursorHome,
        Self::MoveCursorEnd,
        Self::Submit,
        Self::SteerInterrupt,
        Self::InsertNewline,
        Self::Backspace,
        Self::Delete,
        Self::KillWordLeft,
        Self::KillWordRight,
        Self::KillToLineStart,
        Self::KillToLineEnd,
        Self::Yank,
        Self::HistoryPrev,
        Self::HistoryNext,
        Self::ReverseSearch,
        Self::ScrollUp,
        Self::ScrollDown,
        Self::PageUp,
        Self::PageDown,
        Self::OpenPalette,
        Self::OpenEditor,
        Self::OpenRewind,
        Self::ClearScreen,
        Self::ToggleExpand,
        Self::DismissOverlay,
        Self::Quit,
        Self::QuitIfEmpty,
    ];

    /// Returns the kebab-case configuration name for this action.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::MoveCursorLeft => "move-cursor-left",
            Self::MoveCursorRight => "move-cursor-right",
            Self::MoveWordLeft => "move-word-left",
            Self::MoveWordRight => "move-word-right",
            Self::MoveLineStart => "move-line-start",
            Self::MoveLineEnd => "move-line-end",
            Self::MoveCursorHome => "move-cursor-home",
            Self::MoveCursorEnd => "move-cursor-end",
            Self::Submit => "submit",
            Self::SteerInterrupt => "steer-interrupt",
            Self::InsertNewline => "insert-newline",
            Self::Backspace => "backspace",
            Self::Delete => "delete",
            Self::KillWordLeft => "kill-word-left",
            Self::KillWordRight => "kill-word-right",
            Self::KillToLineStart => "kill-to-line-start",
            Self::KillToLineEnd => "kill-to-line-end",
            Self::Yank => "yank",
            Self::HistoryPrev => "history-prev",
            Self::HistoryNext => "history-next",
            Self::ReverseSearch => "reverse-search",
            Self::ScrollUp => "scroll-up",
            Self::ScrollDown => "scroll-down",
            Self::PageUp => "page-up",
            Self::PageDown => "page-down",
            Self::OpenPalette => "open-palette",
            Self::OpenEditor => "open-editor",
            Self::OpenRewind => "open-rewind",
            Self::ClearScreen => "clear-screen",
            Self::ToggleExpand => "toggle-expand",
            Self::DismissOverlay => "dismiss-overlay",
            Self::Quit => "quit",
            Self::QuitIfEmpty => "quit-if-empty",
        }
    }

    /// Resolves a kebab-case configuration name to its [`CommandId`].
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|cmd| cmd.name() == name)
    }

    /// Returns a concise human-readable description shown in `/help` and the command palette.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::MoveCursorLeft => "Move cursor left",
            Self::MoveCursorRight => "Move cursor right",
            Self::MoveWordLeft => "Move cursor one word left",
            Self::MoveWordRight => "Move cursor one word right",
            Self::MoveLineStart => "Move cursor to start of line",
            Self::MoveLineEnd => "Move cursor to end of line",
            Self::MoveCursorHome => "Move cursor to start of buffer",
            Self::MoveCursorEnd => "Move cursor to end of buffer",
            Self::Submit => "Submit prompt or slash command",
            Self::SteerInterrupt => "Interrupt active turn and steer agent",
            Self::InsertNewline => "Insert newline",
            Self::Backspace => "Delete character before cursor",
            Self::Delete => "Delete character at cursor",
            Self::KillWordLeft => "Kill word left",
            Self::KillWordRight => "Kill word right",
            Self::KillToLineStart => "Kill to start of line",
            Self::KillToLineEnd => "Kill to end of line",
            Self::Yank => "Yank killed text",
            Self::HistoryPrev => "Previous prompt in history",
            Self::HistoryNext => "Next prompt in history",
            Self::ReverseSearch => "Reverse search prompt history",
            Self::ScrollUp => "Scroll transcript up",
            Self::ScrollDown => "Scroll transcript down",
            Self::PageUp => "Scroll transcript up by page",
            Self::PageDown => "Scroll transcript down by page",
            Self::OpenPalette => "Open command palette",
            Self::OpenEditor => "Edit prompt in $VISUAL / $EDITOR",
            Self::OpenRewind => "Rewind conversation to an earlier turn",
            Self::ClearScreen => "Clear screen (keep recent turns)",
            Self::ToggleExpand => "Toggle tool output",
            Self::DismissOverlay => "Dismiss overlay",
            Self::Quit => "Quit",
            Self::QuitIfEmpty => "Delete char or quit when empty",
        }
    }
}

/// Configurable mapping from [`KeySequence`] to [`CommandId`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keymap {
    bindings: HashMap<KeySequence, CommandId>,
}

impl Default for Keymap {
    fn default() -> Self {
        let mut bindings = HashMap::new();
        bind_default_cursor(&mut bindings);
        bind_default_editing(&mut bindings);
        bind_default_session(&mut bindings);
        Self { bindings }
    }
}

fn insert_chord(
    bindings: &mut HashMap<KeySequence, CommandId>,
    chord: KeyChord,
    command: CommandId,
) {
    bindings.insert(KeySequence::single(chord), command);
}

fn bind_default_cursor(bindings: &mut HashMap<KeySequence, CommandId>) {
    // Cursor: character
    insert_chord(
        bindings,
        KeyChord::plain(KeyCode::Left),
        CommandId::MoveCursorLeft,
    );
    insert_chord(
        bindings,
        KeyChord::plain(KeyCode::Right),
        CommandId::MoveCursorRight,
    );

    // Cursor: word
    insert_chord(
        bindings,
        KeyChord::new(KeyCode::Left, KeyModifiers::CONTROL),
        CommandId::MoveWordLeft,
    );
    insert_chord(
        bindings,
        KeyChord::new(KeyCode::Left, KeyModifiers::ALT),
        CommandId::MoveWordLeft,
    );
    insert_chord(
        bindings,
        KeyChord::new(KeyCode::Right, KeyModifiers::CONTROL),
        CommandId::MoveWordRight,
    );
    insert_chord(
        bindings,
        KeyChord::new(KeyCode::Right, KeyModifiers::ALT),
        CommandId::MoveWordRight,
    );

    // Cursor: line and buffer
    insert_chord(
        bindings,
        KeyChord::plain(KeyCode::Home),
        CommandId::MoveLineStart,
    );
    insert_chord(bindings, KeyChord::ctrl('a'), CommandId::MoveLineStart);
    insert_chord(
        bindings,
        KeyChord::new(KeyCode::Left, KeyModifiers::SUPER),
        CommandId::MoveLineStart,
    );
    insert_chord(
        bindings,
        KeyChord::plain(KeyCode::End),
        CommandId::MoveLineEnd,
    );
    insert_chord(bindings, KeyChord::ctrl('e'), CommandId::MoveLineEnd);
    insert_chord(
        bindings,
        KeyChord::new(KeyCode::Right, KeyModifiers::SUPER),
        CommandId::MoveLineEnd,
    );
    insert_chord(
        bindings,
        KeyChord::new(KeyCode::Home, KeyModifiers::CONTROL),
        CommandId::MoveCursorHome,
    );
    insert_chord(
        bindings,
        KeyChord::new(KeyCode::Up, KeyModifiers::SUPER),
        CommandId::MoveCursorHome,
    );
    insert_chord(
        bindings,
        KeyChord::new(KeyCode::End, KeyModifiers::CONTROL),
        CommandId::MoveCursorEnd,
    );
    insert_chord(
        bindings,
        KeyChord::new(KeyCode::Down, KeyModifiers::SUPER),
        CommandId::MoveCursorEnd,
    );
}

fn bind_default_editing(bindings: &mut HashMap<KeySequence, CommandId>) {
    // Deletion and yank
    insert_chord(
        bindings,
        KeyChord::plain(KeyCode::Backspace),
        CommandId::Backspace,
    );
    insert_chord(
        bindings,
        KeyChord::plain(KeyCode::Delete),
        CommandId::Delete,
    );
    insert_chord(
        bindings,
        KeyChord::new(KeyCode::Backspace, KeyModifiers::CONTROL),
        CommandId::KillWordLeft,
    );
    insert_chord(bindings, KeyChord::ctrl('w'), CommandId::KillWordLeft);
    insert_chord(
        bindings,
        KeyChord::new(KeyCode::Backspace, KeyModifiers::ALT),
        CommandId::KillWordLeft,
    );
    insert_chord(
        bindings,
        KeyChord::new(KeyCode::Delete, KeyModifiers::CONTROL),
        CommandId::KillWordRight,
    );
    insert_chord(
        bindings,
        KeyChord::new(KeyCode::Delete, KeyModifiers::ALT),
        CommandId::KillWordRight,
    );
    insert_chord(bindings, KeyChord::ctrl('u'), CommandId::KillToLineStart);
    insert_chord(
        bindings,
        KeyChord::new(KeyCode::Backspace, KeyModifiers::SUPER),
        CommandId::KillToLineStart,
    );
    insert_chord(bindings, KeyChord::ctrl('k'), CommandId::KillToLineEnd);
    insert_chord(bindings, KeyChord::ctrl('y'), CommandId::Yank);

    // History and search
    insert_chord(bindings, KeyChord::ctrl('p'), CommandId::HistoryPrev);
    insert_chord(bindings, KeyChord::ctrl('n'), CommandId::HistoryNext);
    insert_chord(bindings, KeyChord::ctrl('r'), CommandId::ReverseSearch);

    // Submit and newline
    insert_chord(bindings, KeyChord::plain(KeyCode::Enter), CommandId::Submit);
    insert_chord(
        bindings,
        KeyChord::new(KeyCode::Enter, KeyModifiers::CONTROL),
        CommandId::SteerInterrupt,
    );
    insert_chord(
        bindings,
        KeyChord::new(KeyCode::Enter, KeyModifiers::SHIFT),
        CommandId::InsertNewline,
    );
    insert_chord(bindings, KeyChord::ctrl('j'), CommandId::InsertNewline);
    insert_chord(
        bindings,
        KeyChord::new(KeyCode::Enter, KeyModifiers::ALT),
        CommandId::InsertNewline,
    );
}

fn bind_default_session(bindings: &mut HashMap<KeySequence, CommandId>) {
    // Transcript scroll
    insert_chord(bindings, KeyChord::plain(KeyCode::Up), CommandId::ScrollUp);
    insert_chord(
        bindings,
        KeyChord::plain(KeyCode::Down),
        CommandId::ScrollDown,
    );
    insert_chord(
        bindings,
        KeyChord::plain(KeyCode::PageUp),
        CommandId::PageUp,
    );
    insert_chord(
        bindings,
        KeyChord::plain(KeyCode::PageDown),
        CommandId::PageDown,
    );

    // Session and app
    insert_chord(
        bindings,
        KeyChord::new(
            KeyCode::Char('p'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        CommandId::OpenPalette,
    );
    insert_chord(
        bindings,
        KeyChord::new(
            KeyCode::Char('p'),
            KeyModifiers::SUPER | KeyModifiers::SHIFT,
        ),
        CommandId::OpenPalette,
    );
    insert_chord(bindings, KeyChord::ctrl('g'), CommandId::OpenEditor);
    bindings.insert(
        KeySequence::from_chords(vec![KeyChord::ctrl('x'), KeyChord::ctrl('e')]),
        CommandId::OpenEditor,
    );
    bindings.insert(
        KeySequence::from_chords(vec![
            KeyChord::plain(KeyCode::Esc),
            KeyChord::plain(KeyCode::Esc),
        ]),
        CommandId::OpenRewind,
    );
    insert_chord(bindings, KeyChord::ctrl('l'), CommandId::ClearScreen);
    insert_chord(bindings, KeyChord::ctrl('o'), CommandId::ToggleExpand);
    insert_chord(
        bindings,
        KeyChord::plain(KeyCode::Esc),
        CommandId::DismissOverlay,
    );
    insert_chord(bindings, KeyChord::ctrl('c'), CommandId::Quit);
    insert_chord(bindings, KeyChord::ctrl('d'), CommandId::QuitIfEmpty);
}

impl Keymap {
    /// Builds a [`Keymap`] by applying `[keybindings]` overrides on top of [`Keymap::default`].
    ///
    /// Each configured action replaces all default sequences for that action. An empty list unbinds
    /// the action completely.
    pub fn from_config(config: &KeybindingsConfig) -> Result<Self, KeymapError> {
        let mut keymap = Self::default();
        for (action_name, binding_value) in config {
            let command = CommandId::from_name(action_name)
                .ok_or_else(|| KeymapError::UnknownAction(action_name.clone()))?;
            keymap.unbind_command(command);
            for raw_sequence in binding_value.chords() {
                let sequence = raw_sequence.parse::<KeySequence>()?;
                keymap.bind(sequence, command);
            }
        }
        Ok(keymap)
    }

    /// Binds or overrides `sequence` to trigger `command`.
    pub fn bind(&mut self, sequence: impl Into<KeySequence>, command: CommandId) {
        self.bindings.insert(sequence.into(), command);
    }

    /// Removes any single-chord binding for `chord`.
    pub fn unbind(&mut self, chord: &KeyChord) {
        self.bindings.remove(&KeySequence::single(*chord));
    }

    /// Removes any binding for `sequence`.
    pub fn unbind_sequence(&mut self, sequence: &KeySequence) {
        self.bindings.remove(sequence);
    }

    /// Removes every sequence currently bound to `command`.
    pub fn unbind_command(&mut self, command: CommandId) {
        self.bindings.retain(|_, bound| *bound != command);
    }

    /// Returns all single-chord bindings for `command` in deterministic display order.
    #[must_use]
    pub fn chords_for(&self, command: CommandId) -> Vec<KeyChord> {
        let mut chords: Vec<KeyChord> = self
            .bindings
            .iter()
            .filter_map(|(seq, &bound)| {
                if bound == command && seq.len() == 1 {
                    seq.chords().first().copied()
                } else {
                    None
                }
            })
            .collect();
        chords.sort_by_key(|chord| (modifier_rank(chord.modifiers), chord.to_string()));
        chords
    }

    /// Returns all sequences currently bound to `command` in deterministic display order.
    #[must_use]
    pub fn sequences_for(&self, command: CommandId) -> Vec<KeySequence> {
        let mut sequences: Vec<KeySequence> = self
            .bindings
            .iter()
            .filter(|&(_, &bound)| bound == command)
            .map(|(seq, _)| seq.clone())
            .collect();
        sequences.sort_by_key(|seq| {
            let first_rank = seq
                .chords()
                .first()
                .map_or(u8::MAX, |chord| modifier_rank(chord.modifiers));
            (seq.len(), first_rank, seq.to_string())
        });
        sequences
    }

    /// Resolves a single terminal [`KeyEvent`] to its bound [`CommandId`], if any.
    pub fn resolve(&self, key: &KeyEvent) -> Option<CommandId> {
        self.bindings
            .get(&KeySequence::single(KeyChord::from(key)))
            .copied()
    }

    /// Resolves a candidate [`KeyChord`] prefix against all bound sequences.
    #[must_use]
    pub fn resolve_sequence(&self, prefix: &[KeyChord]) -> KeyMatch {
        if prefix.is_empty() {
            return KeyMatch::None;
        }

        let mut exact = None;
        let mut has_longer = false;
        for (seq, &cmd) in &self.bindings {
            let chords = seq.chords();
            if chords == prefix {
                exact = Some(cmd);
            } else if chords.len() > prefix.len() && chords.starts_with(prefix) {
                has_longer = true;
            }
        }

        match (exact, has_longer) {
            (Some(cmd), true) => KeyMatch::ExactAndPrefix(cmd),
            (Some(cmd), false) => KeyMatch::Exact(cmd),
            (None, true) => KeyMatch::Prefix,
            (None, false) => KeyMatch::None,
        }
    }
}

const fn modifier_rank(modifiers: KeyModifiers) -> u8 {
    if modifiers.is_empty() {
        0
    } else if modifiers.bits() == KeyModifiers::SHIFT.bits() {
        1
    } else if modifiers.contains(KeyModifiers::CONTROL) {
        2
    } else if modifiers.contains(KeyModifiers::ALT) {
        3
    } else if modifiers.contains(KeyModifiers::SUPER) {
        4
    } else {
        5
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ox_core::config::{KeyBindingValue, KeybindingsConfig};

    use super::{CommandId, KeyChord, KeyMatch, KeySequence, Keymap, KeymapError};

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
        assert_eq!(
            keymap.resolve(&KeyEvent::new(
                KeyCode::Char('P'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )),
            Some(CommandId::OpenPalette)
        );
        assert_eq!(
            keymap.resolve(&KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
            Some(CommandId::SteerInterrupt)
        );
        assert_eq!(
            keymap.resolve(&KeyEvent::new(
                KeyCode::Char('p'),
                KeyModifiers::SUPER | KeyModifiers::SHIFT
            )),
            Some(CommandId::OpenPalette)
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

    #[test]
    fn key_chord_parses_and_formats_canonically() {
        assert_eq!(KeyChord::ctrl('Q'), KeyChord::ctrl('q'));
        assert_eq!(KeyChord::alt('X'), KeyChord::alt('x'));

        let cases = [
            ("ctrl+q", KeyChord::ctrl('q'), "Ctrl+Q"),
            (
                "Control+Shift+P",
                KeyChord::new(
                    KeyCode::Char('p'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                ),
                "Ctrl+Shift+P",
            ),
            (
                "cmd+shift+p",
                KeyChord::new(
                    KeyCode::Char('p'),
                    KeyModifiers::SUPER | KeyModifiers::SHIFT,
                ),
                "Shift+Cmd+P",
            ),
            (
                "opt+backspace",
                KeyChord::new(KeyCode::Backspace, KeyModifiers::ALT),
                "Alt+Backspace",
            ),
            (
                "meta+pageup",
                KeyChord::new(KeyCode::PageUp, KeyModifiers::ALT),
                "Alt+PageUp",
            ),
            (
                "Ctrl+Plus",
                KeyChord::new(KeyCode::Char('+'), KeyModifiers::CONTROL),
                "Ctrl+Plus",
            ),
            (
                "cmd+plus",
                KeyChord::new(KeyCode::Char('+'), KeyModifiers::SUPER),
                "Cmd+Plus",
            ),
            ("plus", KeyChord::plain(KeyCode::Char('+')), "Plus"),
            ("space", KeyChord::plain(KeyCode::Char(' ')), "Space"),
            ("f12", KeyChord::plain(KeyCode::F(12)), "F12"),
            ("return", KeyChord::plain(KeyCode::Enter), "Enter"),
            ("escape", KeyChord::plain(KeyCode::Esc), "Esc"),
        ];

        for (raw, expected, formatted) in cases {
            let parsed: KeyChord = raw.parse().unwrap_or_else(|e| panic!("parse {raw}: {e}"));
            assert_eq!(parsed, expected, "input: {raw}");
            assert_eq!(parsed.to_string(), formatted, "display: {raw}");
            assert_eq!(
                formatted.parse::<KeyChord>().expect("roundtrip display"),
                expected
            );
        }
    }

    #[test]
    fn key_chord_rejects_invalid_inputs() {
        for bad in [
            "",
            "   ",
            "Ctrl+",
            "Ctrl++",
            "+",
            "+a",
            "Hyper+a",
            "Ctrl+UnknownKey",
            "F13",
        ] {
            assert!(
                matches!(
                    bad.parse::<KeyChord>(),
                    Err(KeymapError::InvalidChord { .. })
                ),
                "expected {bad:?} to fail"
            );
        }
    }

    #[test]
    fn command_id_all_roundtrips_names_and_descriptions() {
        for &cmd in CommandId::ALL {
            assert_eq!(CommandId::from_name(cmd.name()), Some(cmd));
            assert_ne!(cmd.description(), "");
        }
        assert_eq!(CommandId::from_name("does-not-exist"), None);
    }

    #[test]
    fn from_config_overrides_unbinds_and_validates() {
        let mut config = KeybindingsConfig::new();
        config.insert("quit".into(), KeyBindingValue::Single("Ctrl+Q".into()));
        config.insert(
            "toggle-expand".into(),
            KeyBindingValue::Multiple(Vec::new()),
        );
        config.insert(
            "open-palette".into(),
            KeyBindingValue::Multiple(vec!["Ctrl+K".into(), "F1".into()]),
        );

        let keymap = Keymap::from_config(&config).expect("valid config");
        assert_eq!(
            keymap.resolve(&KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            None
        );
        assert_eq!(
            keymap.resolve(&KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)),
            Some(CommandId::Quit)
        );
        assert_eq!(keymap.chords_for(CommandId::ToggleExpand), []);
        assert_eq!(
            keymap.chords_for(CommandId::OpenPalette),
            vec![KeyChord::plain(KeyCode::F(1)), KeyChord::ctrl('k')]
        );

        let mut bad_action = KeybindingsConfig::new();
        bad_action.insert(
            "no-such-action".into(),
            KeyBindingValue::Single("Ctrl+X".into()),
        );
        assert_eq!(
            Keymap::from_config(&bad_action),
            Err(KeymapError::UnknownAction("no-such-action".into()))
        );
    }

    #[test]
    fn chords_for_orders_plain_shift_ctrl_alt_cmd() {
        let keymap = Keymap::default();
        let format_chords = |cmd| -> Vec<String> {
            keymap
                .chords_for(cmd)
                .into_iter()
                .map(|c| c.to_string())
                .collect()
        };

        assert_eq!(
            format_chords(CommandId::MoveWordLeft),
            ["Ctrl+Left", "Alt+Left"]
        );
        assert_eq!(
            format_chords(CommandId::MoveWordRight),
            ["Ctrl+Right", "Alt+Right"]
        );
        assert_eq!(
            format_chords(CommandId::MoveLineStart),
            ["Home", "Ctrl+A", "Cmd+Left"]
        );
        assert_eq!(
            format_chords(CommandId::MoveLineEnd),
            ["End", "Ctrl+E", "Cmd+Right"]
        );
        assert_eq!(
            format_chords(CommandId::MoveCursorHome),
            ["Ctrl+Home", "Cmd+Up"]
        );
        assert_eq!(
            format_chords(CommandId::MoveCursorEnd),
            ["Ctrl+End", "Cmd+Down"]
        );
        assert_eq!(
            format_chords(CommandId::KillWordLeft),
            ["Ctrl+Backspace", "Ctrl+W", "Alt+Backspace"]
        );
        assert_eq!(
            format_chords(CommandId::KillWordRight),
            ["Ctrl+Delete", "Alt+Delete"]
        );
        assert_eq!(
            format_chords(CommandId::KillToLineStart),
            ["Ctrl+U", "Cmd+Backspace"]
        );
        assert_eq!(
            format_chords(CommandId::InsertNewline),
            ["Shift+Enter", "Ctrl+J", "Alt+Enter"]
        );
        assert_eq!(
            format_chords(CommandId::OpenPalette),
            ["Ctrl+Shift+P", "Shift+Cmd+P"]
        );
    }

    #[test]
    fn key_sequence_parses_formats_and_rejects_empty() {
        let single: KeySequence = "Ctrl+G".parse().expect("parse single chord");
        assert_eq!(single.len(), 1);
        assert!(!single.is_empty());
        assert_eq!(single.to_string(), "Ctrl+G");

        let seq: KeySequence = "  ctrl+x   ctrl+e  ".parse().expect("parse chord sequence");
        assert_eq!(
            seq,
            KeySequence::from_chords(vec![KeyChord::ctrl('x'), KeyChord::ctrl('e')])
        );
        assert_eq!(seq.len(), 2);
        assert_eq!(seq.to_string(), "Ctrl+X Ctrl+E");
        assert_eq!(
            seq.to_string()
                .parse::<KeySequence>()
                .expect("roundtrip display"),
            seq
        );

        let esc_esc: KeySequence = "esc esc".parse().expect("parse Esc Esc");
        assert_eq!(esc_esc.to_string(), "Esc Esc");

        for bad in ["", "   ", "Ctrl+X BadKey"] {
            assert!(
                matches!(
                    bad.parse::<KeySequence>(),
                    Err(KeymapError::InvalidChord { .. })
                ),
                "expected {bad:?} to fail"
            );
        }
    }

    #[test]
    fn default_keymap_resolves_multi_key_sequences_and_prefixes() {
        let keymap = Keymap::default();

        assert_eq!(
            keymap.resolve_sequence(&[]),
            KeyMatch::None,
            "empty prefix should not match"
        );
        assert_eq!(
            keymap.resolve_sequence(&[KeyChord::plain(KeyCode::Esc)]),
            KeyMatch::ExactAndPrefix(CommandId::DismissOverlay)
        );
        assert_eq!(
            keymap
                .resolve_sequence(&[KeyChord::plain(KeyCode::Esc), KeyChord::plain(KeyCode::Esc),]),
            KeyMatch::Exact(CommandId::OpenRewind)
        );
        assert_eq!(
            keymap.resolve_sequence(&[KeyChord::ctrl('x')]),
            KeyMatch::Prefix
        );
        assert_eq!(
            keymap.resolve_sequence(&[KeyChord::ctrl('x'), KeyChord::ctrl('e')]),
            KeyMatch::Exact(CommandId::OpenEditor)
        );
        assert_eq!(
            keymap.resolve_sequence(&[KeyChord::ctrl('g')]),
            KeyMatch::Exact(CommandId::OpenEditor)
        );
        assert_eq!(
            keymap.resolve_sequence(&[KeyChord::ctrl('x'), KeyChord::ctrl('a')]),
            KeyMatch::None
        );

        let editor_sequences: Vec<String> = keymap
            .sequences_for(CommandId::OpenEditor)
            .into_iter()
            .map(|seq| seq.to_string())
            .collect();
        assert_eq!(editor_sequences, ["Ctrl+G", "Ctrl+X Ctrl+E"]);

        let rewind_sequences: Vec<String> = keymap
            .sequences_for(CommandId::OpenRewind)
            .into_iter()
            .map(|seq| seq.to_string())
            .collect();
        assert_eq!(rewind_sequences, ["Esc Esc"]);
    }

    #[test]
    fn from_config_supports_multi_key_sequences() {
        let mut config = KeybindingsConfig::new();
        config.insert(
            "open-rewind".into(),
            KeyBindingValue::Single("Ctrl+X r".into()),
        );
        let keymap = Keymap::from_config(&config).expect("valid sequence override");
        assert_eq!(
            keymap
                .resolve_sequence(&[KeyChord::plain(KeyCode::Esc), KeyChord::plain(KeyCode::Esc),]),
            KeyMatch::None
        );
        assert_eq!(
            keymap.resolve_sequence(&[KeyChord::ctrl('x'), KeyChord::plain(KeyCode::Char('r'))]),
            KeyMatch::Exact(CommandId::OpenRewind)
        );
    }
}
