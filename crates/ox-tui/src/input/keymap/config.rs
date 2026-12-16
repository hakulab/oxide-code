//! Declarative TUI keybinding override configuration (`[keybindings]` in `config.toml`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Zero or more key sequence strings bound to a single TUI action.
///
/// An empty list (`[]`) unbinds the action completely.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum KeyBindingValue {
    /// A single key sequence string (for example `"Ctrl+Q"`).
    Single(String),
    /// Zero or more key sequence strings (for example `["Ctrl+Shift+P", "Cmd+Shift+P"]`).
    Multiple(Vec<String>),
}

impl KeyBindingValue {
    /// Returns the configured key sequence strings in declaration order.
    #[must_use]
    pub fn chords(&self) -> Vec<&str> {
        match self {
            Self::Single(chord) => vec![chord.as_str()],
            Self::Multiple(chords) => chords.iter().map(String::as_str).collect(),
        }
    }
}

/// Mapping from kebab-case TUI action names to key sequence strings.
pub type KeybindingsConfig = BTreeMap<String, KeyBindingValue>;

/// Deserializes a [`KeybindingsConfig`] from a merged `[keybindings]` TOML table.
pub fn parse_keybindings_table(table: toml::Table) -> Result<KeybindingsConfig, toml::de::Error> {
    toml::Value::Table(table).try_into()
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use serde::Deserialize;

    use super::{KeyBindingValue, KeybindingsConfig, parse_keybindings_table};

    #[derive(Debug, Deserialize)]
    struct Wrapper {
        #[serde(default)]
        keybindings: KeybindingsConfig,
    }

    #[test]
    fn parses_single_multiple_and_empty_keybindings() {
        let raw = indoc! {r#"
            [keybindings]
            quit = "Ctrl+Q"
            open-palette = ["Ctrl+Shift+P", "Cmd+Shift+P"]
            toggle-expand = []
        "#};

        let parsed: Wrapper = toml::from_str(raw).expect("parse keybindings");
        assert_eq!(
            parsed.keybindings["quit"],
            KeyBindingValue::Single("Ctrl+Q".into())
        );
        assert_eq!(parsed.keybindings["quit"].chords(), vec!["Ctrl+Q"]);

        assert_eq!(
            parsed.keybindings["open-palette"],
            KeyBindingValue::Multiple(vec!["Ctrl+Shift+P".into(), "Cmd+Shift+P".into()])
        );
        assert_eq!(
            parsed.keybindings["open-palette"].chords(),
            vec!["Ctrl+Shift+P", "Cmd+Shift+P"]
        );

        assert_eq!(
            parsed.keybindings["toggle-expand"],
            KeyBindingValue::Multiple(Vec::new())
        );
        assert_eq!(
            parsed.keybindings["toggle-expand"].chords(),
            [] as [&str; 0]
        );

        let table: toml::Table = toml::from_str(indoc! {r#"
            quit = "Ctrl+Q"
            open-palette = ["Ctrl+Shift+P", "Cmd+Shift+P"]
            toggle-expand = []
        "#})
        .unwrap();
        let from_table = parse_keybindings_table(table).unwrap();
        assert_eq!(from_table["quit"], KeyBindingValue::Single("Ctrl+Q".into()));
        assert_eq!(
            from_table["open-palette"],
            KeyBindingValue::Multiple(vec!["Ctrl+Shift+P".into(), "Cmd+Shift+P".into()])
        );
        assert_eq!(
            from_table["toggle-expand"],
            KeyBindingValue::Multiple(Vec::new())
        );

        let empty = parse_keybindings_table(toml::Table::new()).unwrap();
        assert!(empty.is_empty());

        let invalid_cases = [
            ("integer value", "quit = 123"),
            ("boolean value", "quit = true"),
            ("mixed array", r#"quit = ["Ctrl+Q", 42]"#),
            (
                "nested table",
                indoc! {r#"
                    [quit]
                    key = "Ctrl+Q"
                "#},
            ),
        ];
        for (name, src) in invalid_cases {
            let invalid: toml::Table = toml::from_str(src).unwrap();
            assert!(
                parse_keybindings_table(invalid).is_err(),
                "{name}: expected parse error"
            );
        }
    }
}
