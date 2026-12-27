//! Declarative TUI keybinding override configuration (`[keybindings]` in `config.toml`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// An empty list (`[]`) unbinds the action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum KeyBindingValue {
    Single(String),
    Multiple(Vec<String>),
}

impl KeyBindingValue {
    #[must_use]
    pub fn chords(&self) -> Vec<&str> {
        match self {
            Self::Single(chord) => vec![chord.as_str()],
            Self::Multiple(chords) => chords.iter().map(String::as_str).collect(),
        }
    }
}

/// Maps kebab-case action names to key sequence strings.
pub type KeybindingsConfig = BTreeMap<String, KeyBindingValue>;

pub fn parse_keybindings_table(table: toml::Table) -> Result<KeybindingsConfig, toml::de::Error> {
    toml::Value::Table(table).try_into()
}
