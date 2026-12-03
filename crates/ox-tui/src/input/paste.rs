//! Bracketed paste normalization and long-paste folding chip storage.

use crate::input::text_input::TextInput;

/// Outcome of inserting pasted text into [`PasteStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PasteResult {
    /// Short paste inserted directly into the input buffer.
    Inline(String),
    /// Long paste folded into a compact placeholder chip.
    Folded(String),
}

/// Stored payload for a single folded paste chip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PasteChunk {
    /// Monotonically increasing identifier for this pasted chunk.
    pub(crate) id: usize,
    /// Placeholder chip text inserted into the input buffer.
    pub(crate) placeholder: String,
    /// Normalized raw pasted content.
    pub(crate) content: String,
}

/// Session-scoped store mapping folded paste placeholder chips back to raw text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PasteStore {
    next_id: usize,
    chunks: Vec<PasteChunk>,
}

impl PasteStore {
    /// Normalizes line endings and either returns inline text or stores a folded paste chip.
    pub(crate) fn insert(
        &mut self,
        text: String,
        max_lines: usize,
        max_chars: usize,
    ) -> PasteResult {
        let normalized = normalize_line_endings(text);
        let line_count = normalized.lines().count();
        let char_count = normalized.chars().count();

        if line_count <= max_lines && char_count <= max_chars {
            return PasteResult::Inline(normalized);
        }

        self.next_id += 1;
        let id = self.next_id;
        let placeholder = if line_count > max_lines {
            format!("[Pasted text #{id} +{line_count} lines]")
        } else {
            format!("[Pasted text #{id} +{char_count} chars]")
        };

        self.chunks.push(PasteChunk {
            id,
            placeholder: placeholder.clone(),
            content: normalized,
        });
        PasteResult::Folded(placeholder)
    }

    /// Replaces every stored placeholder chip in `text` with its raw pasted content.
    #[must_use]
    pub(crate) fn expand_all(&self, text: &str) -> String {
        if self.chunks.is_empty() {
            return text.to_owned();
        }
        let mut expanded = text.to_owned();
        for chunk in &self.chunks {
            expanded = expanded.replace(&chunk.placeholder, &chunk.content);
        }
        expanded
    }

    /// Returns the `(start, end)` byte span of a placeholder chip ending immediately at `cursor`.
    #[must_use]
    pub(crate) fn span_ending_at(&self, text: &str, cursor: usize) -> Option<(usize, usize)> {
        let before = text.get(..cursor)?;
        for chunk in &self.chunks {
            if before.ends_with(&chunk.placeholder) {
                return Some((cursor - chunk.placeholder.len(), cursor));
            }
        }
        None
    }

    /// Returns the `(start, end)` byte span of a placeholder chip starting immediately at `cursor`.
    #[must_use]
    pub(crate) fn span_starting_at(&self, text: &str, cursor: usize) -> Option<(usize, usize)> {
        let after = text.get(cursor..)?;
        for chunk in &self.chunks {
            if after.starts_with(&chunk.placeholder) {
                return Some((cursor, cursor + chunk.placeholder.len()));
            }
        }
        None
    }

    /// Expands a placeholder chip at or adjacent to the cursor in `input` back to its raw text.
    ///
    /// Returns `true` if a chip was found and expanded.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "reserved for keybinding to expand paste chips in place"
        )
    )]
    pub(crate) fn expand_at_cursor(&mut self, input: &mut TextInput) -> bool {
        let text = input.as_str();
        let cursor = input.cursor();

        let span = self
            .span_ending_at(text, cursor)
            .or_else(|| self.span_starting_at(text, cursor))
            .or_else(|| self.span_containing(text, cursor));

        let Some((start, end)) = span else {
            return false;
        };

        let placeholder = &text[start..end];
        let Some(content) = self
            .chunks
            .iter()
            .find(|chunk| chunk.placeholder == placeholder)
            .map(|chunk| chunk.content.clone())
        else {
            return false;
        };

        input.replace_range(start, end, &content);
        true
    }

    /// Clears all stored paste chunks and resets the chip counter.
    pub(crate) fn clear(&mut self) {
        self.chunks.clear();
        self.next_id = 0;
    }

    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "helper for expand_at_cursor when cursor is inside a chip"
        )
    )]
    fn span_containing(&self, text: &str, cursor: usize) -> Option<(usize, usize)> {
        for chunk in &self.chunks {
            for (start, _) in text.match_indices(&chunk.placeholder) {
                let end = start + chunk.placeholder.len();
                if start < cursor && cursor < end {
                    return Some((start, end));
                }
            }
        }
        None
    }
}

fn normalize_line_endings(text: String) -> String {
    if !text.contains('\r') {
        return text;
    }
    text.replace("\r\n", "\n").replace('\r', "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_paste_is_inline_and_normalizes_line_endings() {
        let mut store = PasteStore::default();
        let result = store.insert("line1\r\nline2\rline3".into(), 8, 500);
        assert_eq!(result, PasteResult::Inline("line1\nline2\nline3".into()));
        assert_eq!(
            store.expand_all("line1\nline2\nline3"),
            "line1\nline2\nline3"
        );
    }

    #[test]
    fn long_paste_by_lines_folds_and_expands() {
        let mut store = PasteStore::default();
        let content = (1..=10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\r\n");

        let result = store.insert(content, 8, 500);
        assert_eq!(
            result,
            PasteResult::Folded("[Pasted text #1 +10 lines]".into())
        );

        let expected = (1..=10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            store.expand_all("prefix [Pasted text #1 +10 lines] suffix"),
            format!("prefix {expected} suffix")
        );
    }

    #[test]
    fn long_paste_by_chars_folds_with_char_label() {
        let mut store = PasteStore::default();
        let content = "a".repeat(501);
        let result = store.insert(content.clone(), 8, 500);
        assert_eq!(
            result,
            PasteResult::Folded("[Pasted text #1 +501 chars]".into())
        );
        assert_eq!(store.expand_all("[Pasted text #1 +501 chars]"), content);
    }

    #[test]
    fn spans_detect_chip_boundaries_and_expand_at_cursor() {
        let mut store = PasteStore::default();
        let content = "x".repeat(20);
        let PasteResult::Folded(chip) = store.insert(content.clone(), 8, 10) else {
            panic!("expected folded paste");
        };

        let mut input = TextInput::default();
        input.insert_str("hi ");
        input.insert_str(&chip);
        let end = input.cursor();
        let start = end - chip.len();

        assert_eq!(
            store.span_ending_at(input.as_str(), end),
            Some((start, end))
        );
        assert_eq!(
            store.span_starting_at(input.as_str(), start),
            Some((start, end))
        );
        assert!(store.expand_at_cursor(&mut input));
        assert_eq!(input.as_str(), format!("hi {content}"));

        store.clear();
        assert_eq!(store.expand_all(&chip), chip);
    }
}
