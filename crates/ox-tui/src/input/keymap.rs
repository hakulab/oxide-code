//! Data-driven keymap resolving terminal key sequences to semantic command IDs.

mod config;

use std::borrow::Borrow;
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use thiserror::Error;
use unicode_width::UnicodeWidthStr as _;

pub use config::{KeybindingsConfig, parse_keybindings_table};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum KeymapError {
    #[error("unknown keybinding action `{0}`")]
    UnknownAction(String),
    #[error("invalid key chord `{chord}`: {reason}")]
    InvalidChord { chord: String, reason: &'static str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyChord {
    pub code: KeyCode,
    pub modifiers: KeyModifiers,
}

impl KeyChord {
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

    pub const fn plain(code: KeyCode) -> Self {
        Self::new(code, KeyModifiers::NONE)
    }

    pub const fn ctrl(ch: char) -> Self {
        Self::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
    }

    pub const fn alt(ch: char) -> Self {
        Self::new(KeyCode::Char(ch), KeyModifiers::ALT)
    }

    const fn with_modifier(self, modifier: KeyModifiers) -> Self {
        Self::new(self.code, self.modifiers.union(modifier))
    }

    #[must_use]
    pub const fn with_ctrl(self) -> Self {
        self.with_modifier(KeyModifiers::CONTROL)
    }

    #[must_use]
    pub const fn with_alt(self) -> Self {
        self.with_modifier(KeyModifiers::ALT)
    }

    #[must_use]
    pub const fn with_shift(self) -> Self {
        self.with_modifier(KeyModifiers::SHIFT)
    }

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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct KeySequence(Vec<KeyChord>);

impl KeySequence {
    #[must_use]
    pub fn single(chord: KeyChord) -> Self {
        Self(vec![chord])
    }

    #[must_use]
    pub const fn from_chords(chords: Vec<KeyChord>) -> Self {
        Self(chords)
    }

    #[must_use]
    pub fn chords(&self) -> &[KeyChord] {
        &self.0
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.0.len()
    }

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyMatch {
    Exact(CommandId),
    ExactAndPrefix(CommandId),
    Prefix,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandId {
    MoveCursorLeft,
    MoveCursorRight,
    MoveWordLeft,
    MoveWordRight,
    MoveLineStart,
    MoveLineEnd,
    MoveCursorHome,
    MoveCursorEnd,
    Backspace,
    Delete,
    KillWordLeft,
    KillWordRight,
    KillToLineStart,
    KillToLineEnd,
    ClearInput,
    Yank,
    Undo,
    Redo,
    PasteClipboard,
    HistoryPrev,
    HistoryNext,
    ReverseSearch,
    Submit,
    SteerInterrupt,
    InsertNewline,
    ScrollUp,
    ScrollDown,
    PageUp,
    PageDown,
    OpenPalette,
    OpenEditor,
    OpenRewind,
    ClearScreen,
    ToggleExpand,
    ToggleFocus,
    ToggleSideChat,
    ToggleDiffPane,
    ToggleAgentsPane,
    FocusPrevPane,
    FocusNextPane,
    ResizeDockShrink,
    ResizeDockGrow,
    ToggleMouseCapture,
    SelectModel,
    CycleEffort,
    CycleSessionMode,
    DetachTask,
    DismissOverlay,
    Suspend,
    Interrupt,
    DeleteOrEof,
    Quit,
}

impl CommandId {
    /// All variants in display order.
    pub const ALL: &[Self] = &[
        Self::MoveCursorLeft,
        Self::MoveCursorRight,
        Self::MoveWordLeft,
        Self::MoveWordRight,
        Self::MoveLineStart,
        Self::MoveLineEnd,
        Self::MoveCursorHome,
        Self::MoveCursorEnd,
        Self::Backspace,
        Self::Delete,
        Self::KillWordLeft,
        Self::KillWordRight,
        Self::KillToLineStart,
        Self::KillToLineEnd,
        Self::ClearInput,
        Self::Yank,
        Self::Undo,
        Self::Redo,
        Self::PasteClipboard,
        Self::HistoryPrev,
        Self::HistoryNext,
        Self::ReverseSearch,
        Self::Submit,
        Self::SteerInterrupt,
        Self::InsertNewline,
        Self::ScrollUp,
        Self::ScrollDown,
        Self::PageUp,
        Self::PageDown,
        Self::OpenPalette,
        Self::OpenEditor,
        Self::OpenRewind,
        Self::ClearScreen,
        Self::ToggleExpand,
        Self::ToggleFocus,
        Self::ToggleSideChat,
        Self::ToggleDiffPane,
        Self::ToggleAgentsPane,
        Self::FocusPrevPane,
        Self::FocusNextPane,
        Self::ResizeDockShrink,
        Self::ResizeDockGrow,
        Self::ToggleMouseCapture,
        Self::SelectModel,
        Self::CycleEffort,
        Self::CycleSessionMode,
        Self::DetachTask,
        Self::DismissOverlay,
        Self::Suspend,
        Self::Interrupt,
        Self::DeleteOrEof,
        Self::Quit,
    ];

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
            Self::Backspace => "backspace",
            Self::Delete => "delete",
            Self::KillWordLeft => "kill-word-left",
            Self::KillWordRight => "kill-word-right",
            Self::KillToLineStart => "kill-to-line-start",
            Self::KillToLineEnd => "kill-to-line-end",
            Self::ClearInput => "clear-input",
            Self::Yank => "yank",
            Self::Undo => "undo",
            Self::Redo => "redo",
            Self::PasteClipboard => "paste-clipboard",
            Self::HistoryPrev => "history-prev",
            Self::HistoryNext => "history-next",
            Self::ReverseSearch => "reverse-search",
            Self::Submit => "submit",
            Self::SteerInterrupt => "steer-interrupt",
            Self::InsertNewline => "insert-newline",
            Self::ScrollUp => "scroll-up",
            Self::ScrollDown => "scroll-down",
            Self::PageUp => "page-up",
            Self::PageDown => "page-down",
            Self::OpenPalette => "open-palette",
            Self::OpenEditor => "open-editor",
            Self::OpenRewind => "open-rewind",
            Self::ClearScreen => "clear-screen",
            Self::ToggleExpand => "toggle-expand",
            Self::ToggleFocus => "toggle-focus",
            Self::ToggleSideChat => "toggle-side-chat",
            Self::ToggleDiffPane => "toggle-diff-pane",
            Self::ToggleAgentsPane => "toggle-agents-pane",
            Self::FocusPrevPane => "focus-prev-pane",
            Self::FocusNextPane => "focus-next-pane",
            Self::ResizeDockShrink => "resize-dock-shrink",
            Self::ResizeDockGrow => "resize-dock-grow",
            Self::ToggleMouseCapture => "toggle-mouse-capture",
            Self::SelectModel => "select-model",
            Self::CycleEffort => "cycle-effort",
            Self::CycleSessionMode => "cycle-session-mode",
            Self::DetachTask => "detach-task",
            Self::DismissOverlay => "dismiss-overlay",
            Self::Suspend => "suspend",
            Self::Interrupt => "interrupt",
            Self::DeleteOrEof => "delete-or-eof",
            Self::Quit => "quit",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|cmd| cmd.name() == name)
    }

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
            Self::Backspace => "Delete character before cursor",
            Self::Delete => "Delete character at cursor",
            Self::KillWordLeft => "Kill word left",
            Self::KillWordRight => "Kill word right",
            Self::KillToLineStart => "Kill to start of line",
            Self::KillToLineEnd => "Kill to end of line",
            Self::ClearInput => "Clear entire input buffer",
            Self::Yank => "Yank killed text",
            Self::Undo => "Undo last input edit",
            Self::Redo => "Redo last undone input edit",
            Self::PasteClipboard => "Paste image or text from clipboard",
            Self::HistoryPrev => "Move up or previous prompt in history",
            Self::HistoryNext => "Move down or next prompt in history",
            Self::ReverseSearch => "Reverse search prompt history",
            Self::Submit => "Submit prompt or slash command",
            Self::SteerInterrupt => "Interrupt active turn and steer agent",
            Self::InsertNewline => "Insert newline",
            Self::ScrollUp => "Scroll transcript up",
            Self::ScrollDown => "Scroll transcript down",
            Self::PageUp => "Scroll transcript up by page",
            Self::PageDown => "Scroll transcript down by page",
            Self::OpenPalette => "Open command palette",
            Self::OpenEditor => "Edit prompt in $VISUAL / $EDITOR",
            Self::OpenRewind => "Rewind conversation to an earlier turn",
            Self::ClearScreen => "Clear screen (keep recent turns)",
            Self::ToggleExpand => "Toggle expanded thinking and tool output",
            Self::ToggleFocus => "Toggle focus transcript view (collapse completed tool calls)",
            Self::ToggleSideChat => "Toggle or switch focus to the side-chat pane",
            Self::ToggleDiffPane => "Toggle the git diff side pane",
            Self::ToggleAgentsPane => "Toggle the agents sidebar pane",
            Self::FocusPrevPane => "Focus previous visible pane",
            Self::FocusNextPane => "Focus next visible pane",
            Self::ResizeDockShrink => "Shrink active dock pane",
            Self::ResizeDockGrow => "Grow active dock pane",
            Self::ToggleMouseCapture => "Toggle terminal mouse capture for native text selection",
            Self::SelectModel => "Switch active model",
            Self::CycleEffort => "Cycle reasoning effort level",
            Self::CycleSessionMode => "Cycle session mode (Auto -> Plan -> Manual -> YOLO)",
            Self::DetachTask => "Move running foreground task to background",
            Self::DismissOverlay => "Dismiss overlay",
            Self::Suspend => "Suspend TUI to background",
            Self::Interrupt => {
                "Dismiss overlay, interrupt turn, clear input, or quit on double press"
            }
            Self::DeleteOrEof => "Delete character forward, or quit when empty on double press",
            Self::Quit => "Quit",
        }
    }

    #[must_use]
    pub const fn is_text_edit(self) -> bool {
        matches!(
            self,
            Self::Backspace
                | Self::Delete
                | Self::KillWordLeft
                | Self::KillWordRight
                | Self::KillToLineStart
                | Self::KillToLineEnd
                | Self::ClearInput
                | Self::Yank
                | Self::Undo
                | Self::Redo
                | Self::PasteClipboard
                | Self::InsertNewline
                | Self::DeleteOrEof
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keymap {
    bindings: HashMap<KeySequence, CommandId>,
}

const DEFAULT_BINDINGS: &[(CommandId, &[&str])] = &[
    (CommandId::MoveCursorLeft, &["left"]),
    (CommandId::MoveCursorRight, &["right"]),
    (CommandId::MoveWordLeft, &["ctrl+left", "alt+left"]),
    (CommandId::MoveWordRight, &["ctrl+right", "alt+right"]),
    (CommandId::MoveLineStart, &["home", "ctrl+a", "super+left"]),
    (CommandId::MoveLineEnd, &["end", "ctrl+e", "super+right"]),
    (CommandId::MoveCursorHome, &["ctrl+home", "super+up"]),
    (CommandId::MoveCursorEnd, &["ctrl+end", "super+down"]),
    (CommandId::Backspace, &["backspace"]),
    (CommandId::Delete, &["delete"]),
    (
        CommandId::KillWordLeft,
        &["ctrl+backspace", "ctrl+w", "alt+backspace"],
    ),
    (CommandId::KillWordRight, &["ctrl+delete", "alt+delete"]),
    (CommandId::KillToLineStart, &["ctrl+u", "super+backspace"]),
    (CommandId::KillToLineEnd, &["ctrl+k"]),
    (CommandId::ClearInput, &["alt+u"]),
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
    (CommandId::SteerInterrupt, &["ctrl+enter", "alt+enter"]),
    (CommandId::InsertNewline, &["shift+enter", "ctrl+j"]),
    (CommandId::ScrollUp, &["shift+up"]),
    (CommandId::ScrollDown, &["shift+down"]),
    (CommandId::PageUp, &["pageup"]),
    (CommandId::PageDown, &["pagedown"]),
    (CommandId::OpenPalette, &["ctrl+shift+p", "super+shift+p"]),
    (CommandId::OpenEditor, &["ctrl+g", "ctrl+x ctrl+e"]),
    (CommandId::OpenRewind, &["esc esc"]),
    (CommandId::ClearScreen, &["ctrl+l"]),
    (CommandId::ToggleExpand, &["ctrl+o"]),
    (CommandId::ToggleFocus, &["ctrl+shift+o", "alt+o"]),
    (CommandId::ToggleSideChat, &["alt+s"]),
    (CommandId::ToggleDiffPane, &["ctrl+x ctrl+d"]),
    (CommandId::ToggleAgentsPane, &["alt+a", "ctrl+x ctrl+a"]),
    (CommandId::FocusPrevPane, &["alt+[", "ctrl+x ["]),
    (CommandId::FocusNextPane, &["alt+]", "ctrl+x ]"]),
    (CommandId::ResizeDockShrink, &["alt+shift+left", "ctrl+x <"]),
    (CommandId::ResizeDockGrow, &["alt+shift+right", "ctrl+x >"]),
    (CommandId::SelectModel, &["alt+m"]),
    (CommandId::CycleEffort, &["alt+t"]),
    (CommandId::CycleSessionMode, &["shift+tab"]),
    (CommandId::DetachTask, &["ctrl+b ctrl+b"]),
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
    /// Applies `[keybindings]` overrides on top of [`Keymap::default`].
    ///
    /// Each entry replaces all default sequences for that action, and an empty list unbinds it.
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

    pub fn bind(&mut self, sequence: impl Into<KeySequence>, command: CommandId) {
        self.bindings.insert(sequence.into(), command);
    }

    pub fn unbind(&mut self, chord: &KeyChord) {
        self.bindings.remove(&[*chord][..]);
    }

    pub fn unbind_command(&mut self, command: CommandId) {
        self.bindings.retain(|_, bound| *bound != command);
    }

    /// Returns the next chord when `prefix` starts a sequence bound to `command`.
    #[must_use]
    pub fn next_chord_for_prefix(
        &self,
        prefix: &[KeyChord],
        command: CommandId,
    ) -> Option<KeyChord> {
        self.bindings.iter().find_map(|(seq, &bound)| {
            if bound == command && seq.len() > prefix.len() && seq.chords().starts_with(prefix) {
                seq.chords().get(prefix.len()).copied()
            } else {
                None
            }
        })
    }

    #[must_use]
    pub fn is_prefix_only_for(&self, prefix: &[KeyChord], command: CommandId) -> bool {
        let mut matched = false;
        for (seq, &bound) in &self.bindings {
            if seq.len() > prefix.len() && seq.chords().starts_with(prefix) {
                if bound != command {
                    return false;
                }
                matched = true;
            }
        }
        matched
    }

    /// Single-chord bindings for `command`, ordered by modifier rank then display name.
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

    /// All bindings for `command`, ordered by length, modifier rank, then display name.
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

    /// Returns the most compact keybinding label for `command`, preferring single-chord bindings
    /// with the fewest modifiers and shortest display width.
    #[must_use]
    pub fn compact_label(&self, command: CommandId) -> Option<String> {
        self.sequences_for(command)
            .into_iter()
            .map(|seq| {
                let chord_count = seq.len();
                let modifier_count: u32 = seq
                    .chords()
                    .iter()
                    .map(|chord| chord.modifiers.bits().count_ones())
                    .sum();
                let label = seq.to_string();
                let width = label.width();
                ((chord_count, modifier_count, width), label)
            })
            .min_by(|(a_key, a_label), (b_key, b_label)| {
                a_key.cmp(b_key).then_with(|| a_label.cmp(b_label))
            })
            .map(|(_, label)| label)
    }

    /// Returns the preferred keybinding label for `command`, avoiding bindings that require
    /// enhanced keyboard reporting (such as `Ctrl+Enter`) when `keyboard_enhancement` is false.
    #[must_use]
    pub(crate) fn preferred_label(
        &self,
        command: CommandId,
        keyboard_enhancement: bool,
    ) -> Option<String> {
        let sequences = self.sequences_for(command);
        let chosen = if keyboard_enhancement {
            sequences.first()
        } else {
            sequences
                .iter()
                .find(|seq| !requires_keyboard_enhancement(seq))
                .or_else(|| sequences.first())
        };
        chosen.map(ToString::to_string)
    }

    pub fn resolve(&self, key: &KeyEvent) -> Option<CommandId> {
        self.bindings.get(&[KeyChord::from(key)][..]).copied()
    }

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

fn requires_keyboard_enhancement(seq: &KeySequence) -> bool {
    seq.chords().iter().any(|chord| {
        matches!(
            chord,
            KeyChord {
                code: KeyCode::Enter,
                modifiers,
            } if modifiers.contains(KeyModifiers::CONTROL)
        )
    })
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
