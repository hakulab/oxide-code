//! Data-driven keymap resolving terminal key sequences to semantic command IDs.

mod config;

use std::borrow::Borrow;
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use thiserror::Error;

pub use config::{KeyBindingValue, KeybindingsConfig, parse_keybindings_table};

/// Errors produced while parsing or applying keybinding configuration.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum KeymapError {
    /// An action name in `[keybindings]` does not match any known [`CommandId`].
    #[error("unknown keybinding action `{0}`")]
    UnknownAction(String),
    /// A key chord string could not be parsed.
    #[error("invalid key chord `{chord}`: {reason}")]
    InvalidChord {
        /// Original chord string from configuration.
        chord: String,
        /// Human-readable reason the chord was rejected.
        reason: &'static str,
    },
}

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
    /// Normalizes `BackTab` to `Shift+Tab` and lowercases ASCII letters when modifiers are
    /// non-empty.
    pub const fn new(code: KeyCode, modifiers: KeyModifiers) -> Self {
        let (code, modifiers) = match code {
            KeyCode::BackTab => (KeyCode::Tab, modifiers.union(KeyModifiers::SHIFT)),
            KeyCode::Char(ch) if !modifiers.is_empty() && ch.is_ascii_alphabetic() => {
                (KeyCode::Char(ch.to_ascii_lowercase()), modifiers)
            }
            other => (other, modifiers),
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

    const fn with_modifier(self, modifier: KeyModifiers) -> Self {
        Self::new(self.code, self.modifiers.union(modifier))
    }

    /// Returns a copy of this chord with `Ctrl` added.
    #[must_use]
    pub const fn with_ctrl(self) -> Self {
        self.with_modifier(KeyModifiers::CONTROL)
    }

    /// Returns a copy of this chord with `Alt` added.
    #[must_use]
    pub const fn with_alt(self) -> Self {
        self.with_modifier(KeyModifiers::ALT)
    }

    /// Returns a copy of this chord with `Shift` added.
    #[must_use]
    pub const fn with_shift(self) -> Self {
        self.with_modifier(KeyModifiers::SHIFT)
    }

    /// Returns a copy of this chord with `Super` (`Cmd` / `Win`) added.
    #[must_use]
    pub const fn with_super(self) -> Self {
        self.with_modifier(KeyModifiers::SUPER)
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

        let code = parse_key_code(key_trimmed).ok_or_else(|| KeymapError::InvalidChord {
            chord: input.to_owned(),
            reason: "unknown key name",
        })?;

        Ok(Self::new(code, modifiers))
    }
}

fn parse_key_code(token: &str) -> Option<KeyCode> {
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

    Some(KeyCode::Char(ch))
}

impl fmt::Display for KeyChord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.modifiers.contains(KeyModifiers::CONTROL) {
            f.write_str("Ctrl+")?;
        }
        if self.modifiers.contains(KeyModifiers::ALT) {
            f.write_str("Alt+")?;
        }
        if self.modifiers.contains(KeyModifiers::SUPER) {
            f.write_str("Cmd+")?;
        }
        if self.modifiers.contains(KeyModifiers::SHIFT) {
            f.write_str("Shift+")?;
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

impl Borrow<[KeyChord]> for KeySequence {
    fn borrow(&self) -> &[KeyChord] {
        &self.0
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

/// Semantic TUI command triggered by a [`KeySequence`].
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
    /// Undo the last edit to the input buffer.
    Undo,
    /// Redo the last undone edit to the input buffer.
    Redo,
    /// Paste an image or text from the local OS clipboard.
    PasteClipboard,
    /// Move up a line in multi-line input or recall the previous prompt from history.
    HistoryPrev,
    /// Move down a line in multi-line input or recall the next prompt from history.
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
    /// Toggle expanded thinking blocks and tool call details.
    ToggleExpand,
    /// Toggle or switch focus to the concurrent side-chat pane.
    ToggleSideChat,
    /// Toggle the right-hand git diff side pane.
    ToggleDiffPane,
    /// Open the interactive model selector overlay.
    SelectModel,
    /// Cycle through the active model's supported reasoning effort levels.
    CycleEffort,
    /// Cycle the active [`ox_core::permissions::SessionMode`].
    CycleSessionMode,
    /// Dismiss an active overlay.
    DismissOverlay,
    /// Suspend the TUI to the background (`SIGTSTP`).
    Suspend,
    /// Dismiss active UI, interrupt an active turn, clear input, or quit on double press.
    Interrupt,
    /// Delete character at cursor, or quit on double press when idle and empty.
    DeleteOrEof,
    /// Exit the TUI immediately.
    Quit,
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
        Self::Undo,
        Self::Redo,
        Self::PasteClipboard,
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
        Self::ToggleSideChat,
        Self::ToggleDiffPane,
        Self::SelectModel,
        Self::CycleEffort,
        Self::CycleSessionMode,
        Self::DismissOverlay,
        Self::Suspend,
        Self::Interrupt,
        Self::DeleteOrEof,
        Self::Quit,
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
            Self::Undo => "undo",
            Self::Redo => "redo",
            Self::PasteClipboard => "paste-clipboard",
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
            Self::ToggleSideChat => "toggle-side-chat",
            Self::ToggleDiffPane => "toggle-diff-pane",
            Self::SelectModel => "select-model",
            Self::CycleEffort => "cycle-effort",
            Self::CycleSessionMode => "cycle-session-mode",
            Self::DismissOverlay => "dismiss-overlay",
            Self::Suspend => "suspend",
            Self::Interrupt => "interrupt",
            Self::DeleteOrEof => "delete-or-eof",
            Self::Quit => "quit",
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
            Self::Undo => "Undo last input edit",
            Self::Redo => "Redo last undone input edit",
            Self::PasteClipboard => "Paste image or text from clipboard",
            Self::HistoryPrev => "Move up or previous prompt in history",
            Self::HistoryNext => "Move down or next prompt in history",
            Self::ReverseSearch => "Reverse search prompt history",
            Self::ScrollUp => "Scroll transcript up",
            Self::ScrollDown => "Scroll transcript down",
            Self::PageUp => "Scroll transcript up by page",
            Self::PageDown => "Scroll transcript down by page",
            Self::OpenPalette => "Open command palette",
            Self::OpenEditor => "Edit prompt in $VISUAL / $EDITOR",
            Self::OpenRewind => "Rewind conversation to an earlier turn",
            Self::ClearScreen => "Clear screen (keep recent turns)",
            Self::ToggleExpand => "Toggle expanded thinking and tool output",
            Self::ToggleSideChat => "Toggle or switch focus to the side-chat pane",
            Self::ToggleDiffPane => "Toggle the git diff side pane",
            Self::SelectModel => "Switch active model",
            Self::CycleEffort => "Cycle reasoning effort level",
            Self::CycleSessionMode => "Cycle session mode (Auto -> Plan -> Manual -> YOLO)",
            Self::DismissOverlay => "Dismiss overlay",
            Self::Suspend => "Suspend TUI to background",
            Self::Interrupt => {
                "Dismiss overlay, interrupt turn, clear input, or quit on double press"
            }
            Self::DeleteOrEof => "Delete character forward, or quit when empty on double press",
            Self::Quit => "Quit",
        }
    }
}

/// Configurable mapping from [`KeySequence`] to [`CommandId`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keymap {
    bindings: HashMap<KeySequence, CommandId>,
}

const DEFAULT_BINDINGS: &[(CommandId, &[&str])] = &[
    // Cursor
    (CommandId::MoveCursorLeft, &["left"]),
    (CommandId::MoveCursorRight, &["right"]),
    (CommandId::MoveWordLeft, &["ctrl+left", "alt+left"]),
    (CommandId::MoveWordRight, &["ctrl+right", "alt+right"]),
    (CommandId::MoveLineStart, &["home", "ctrl+a", "super+left"]),
    (CommandId::MoveLineEnd, &["end", "ctrl+e", "super+right"]),
    (CommandId::MoveCursorHome, &["ctrl+home", "super+up"]),
    (CommandId::MoveCursorEnd, &["ctrl+end", "super+down"]),
    // Editing and history
    (CommandId::Backspace, &["backspace"]),
    (CommandId::Delete, &["delete"]),
    (
        CommandId::KillWordLeft,
        &["ctrl+backspace", "ctrl+w", "alt+backspace"],
    ),
    (CommandId::KillWordRight, &["ctrl+delete", "alt+delete"]),
    (CommandId::KillToLineStart, &["ctrl+u", "super+backspace"]),
    (CommandId::KillToLineEnd, &["ctrl+k"]),
    (CommandId::Yank, &["ctrl+y"]),
    (
        CommandId::Undo,
        &["ctrl+_", "ctrl+shift+-", "alt+z", "super+z"],
    ),
    (CommandId::Redo, &["alt+shift+z", "super+shift+z"]),
    (
        CommandId::PasteClipboard,
        &["ctrl+v", "alt+v", "shift+insert"],
    ),
    (CommandId::HistoryPrev, &["up", "ctrl+p"]),
    (CommandId::HistoryNext, &["down", "ctrl+n"]),
    (CommandId::ReverseSearch, &["ctrl+r"]),
    (CommandId::Submit, &["enter"]),
    (CommandId::SteerInterrupt, &["ctrl+enter"]),
    (
        CommandId::InsertNewline,
        &["shift+enter", "ctrl+j", "alt+enter"],
    ),
    // Transcript scroll and session
    (CommandId::ScrollUp, &["shift+up"]),
    (CommandId::ScrollDown, &["shift+down"]),
    (CommandId::PageUp, &["pageup"]),
    (CommandId::PageDown, &["pagedown"]),
    (CommandId::OpenPalette, &["ctrl+shift+p", "super+shift+p"]),
    (CommandId::OpenEditor, &["ctrl+g", "ctrl+x ctrl+e"]),
    (CommandId::OpenRewind, &["esc esc"]),
    (CommandId::ClearScreen, &["ctrl+l"]),
    (CommandId::ToggleExpand, &["ctrl+o"]),
    (CommandId::ToggleSideChat, &["alt+s"]),
    (CommandId::ToggleDiffPane, &["ctrl+x ctrl+d"]),
    (CommandId::SelectModel, &["alt+m"]),
    (CommandId::CycleEffort, &["alt+t"]),
    (CommandId::CycleSessionMode, &["shift+tab"]),
    (CommandId::DismissOverlay, &["esc"]),
    (CommandId::Suspend, &["ctrl+z"]),
    (CommandId::Interrupt, &["ctrl+c"]),
    (CommandId::DeleteOrEof, &["ctrl+d"]),
];

static DEFAULT_KEYMAP: LazyLock<HashMap<KeySequence, CommandId>> = LazyLock::new(|| {
    let mut bindings = HashMap::new();
    for &(command, sequences) in DEFAULT_BINDINGS {
        for raw in sequences {
            let sequence = KeySequence::from_str(raw).expect("valid built-in keybinding");
            bindings.insert(sequence, command);
        }
    }
    bindings
});

impl Default for Keymap {
    fn default() -> Self {
        Self {
            bindings: DEFAULT_KEYMAP.clone(),
        }
    }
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
        self.bindings.remove(&[*chord][..]);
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
        self.bindings.get(&[KeyChord::from(key)][..]).copied()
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
mod tests;
