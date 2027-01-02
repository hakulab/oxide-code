//! Shared atomic text-edit types, validation, and BOM / CRLF-preserving replacement engine.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Single targeted text replacement within an atomic edit batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextEdit {
    /// Substring to find and replace.
    pub old_text: String,
    /// Replacement text.
    pub new_text: String,
    /// When `true`, replace every non-overlapping occurrence of `old_text`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replace_all: bool,
}

/// Error returned by [`validate_edits`] and [`apply_atomic_edits`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextEditError {
    /// Edit batch contained no operations.
    EmptyEdits,
    /// Edit operation at `index` had an empty `old_text`.
    EmptyOldText {
        /// Zero-based index of the invalid edit operation.
        index: usize,
    },
    /// Edit operation at `index` had identical `old_text` and `new_text`.
    NoOpEdit {
        /// Zero-based index of the invalid edit operation.
        index: usize,
    },
    /// Edit operation at `index` matched no occurrence in `path`.
    NotFound {
        /// Zero-based index of the unmatched edit operation.
        index: usize,
        /// Display path of the target file.
        path: String,
    },
    /// Edit operation at `index` matched multiple non-overlapping occurrences without
    /// `replace_all`.
    AmbiguousMatch {
        /// Zero-based index of the ambiguous edit operation.
        index: usize,
        /// Number of non-overlapping matches found.
        count: usize,
        /// Display path of the target file.
        path: String,
    },
    /// Edit operation at `index` matched multiple overlapping occurrences without `replace_all`.
    OverlappingMatch {
        /// Zero-based index of the ambiguous edit operation.
        index: usize,
        /// Display path of the target file.
        path: String,
    },
    /// Two resolved edit spans in the batch overlapped in `path`.
    OverlappingEdits {
        /// Display path of the target file.
        path: String,
    },
}

impl TextEditError {
    /// Returns `true` when the error comes from edit argument validation.
    #[must_use]
    pub const fn is_invalid_args(&self) -> bool {
        matches!(
            self,
            Self::EmptyEdits | Self::EmptyOldText { .. } | Self::NoOpEdit { .. }
        )
    }
}

impl fmt::Display for TextEditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyEdits => f.write_str("edits must not be empty"),
            Self::EmptyOldText { index } => {
                write!(f, "edits[{index}].old_text must not be empty")
            }
            Self::NoOpEdit { index } => {
                write!(f, "edits[{index}].new_text must differ from old_text")
            }
            Self::NotFound { index, path } => {
                write!(f, "edits[{index}].old_text not found in '{path}'")
            }
            Self::AmbiguousMatch { index, count, path } => write!(
                f,
                "edits[{index}].old_text matched {count} times in '{path}'. Provide more context or set replace_all to true"
            ),
            Self::OverlappingMatch { index, path } => write!(
                f,
                "edits[{index}].old_text matched multiple overlapping occurrences in '{path}'. Provide more context or set replace_all to true"
            ),
            Self::OverlappingEdits { path } => write!(f, "edits overlap in '{path}'"),
        }
    }
}

impl std::error::Error for TextEditError {}

struct ResolvedSpan {
    start: usize,
    end: usize,
    new_text: String,
}

/// Validates that `edits` is non-empty and that every operation has non-empty `old_text`
/// differing from `new_text`.
pub fn validate_edits(edits: &[TextEdit]) -> Result<(), TextEditError> {
    if edits.is_empty() {
        return Err(TextEditError::EmptyEdits);
    }
    for (index, op) in edits.iter().enumerate() {
        if op.old_text.is_empty() {
            return Err(TextEditError::EmptyOldText { index });
        }
        if op.old_text == op.new_text {
            return Err(TextEditError::NoOpEdit { index });
        }
    }
    Ok(())
}

/// Applies an atomic batch of non-overlapping text edits against `raw_content`, preserving any
/// leading UTF-8 BOM and `\r\n` vs `\n` line endings.
pub fn apply_atomic_edits(
    raw_content: &str,
    edits: &[TextEdit],
    display_path: &str,
) -> Result<String, TextEditError> {
    validate_edits(edits)?;

    let (has_bom, body) = match raw_content.strip_prefix('\u{FEFF}') {
        Some(rest) => (true, rest),
        None => (false, raw_content),
    };
    let crlf = uses_crlf(body);
    let lf_body = body.replace("\r\n", "\n");

    let mut spans = Vec::with_capacity(edits.len());
    for (index, op) in edits.iter().enumerate() {
        spans.extend(match_edit_op(&lf_body, op, display_path, index)?);
    }

    spans.sort_unstable_by_key(|span| (span.start, span.end));
    for pair in spans.windows(2) {
        if pair[1].start < pair[0].end {
            return Err(TextEditError::OverlappingEdits {
                path: display_path.to_owned(),
            });
        }
    }

    let mut updated_lf = lf_body;
    for span in spans.iter().rev() {
        updated_lf.replace_range(span.start..span.end, &span.new_text);
    }

    let mut updated = if crlf {
        updated_lf.replace('\n', "\r\n")
    } else {
        updated_lf
    };
    if has_bom {
        updated.insert(0, '\u{FEFF}');
    }
    Ok(updated)
}

fn uses_crlf(body: &str) -> bool {
    matches!(
        body.find('\n'),
        Some(idx) if idx > 0 && body.as_bytes()[idx - 1] == b'\r'
    )
}

fn match_edit_op(
    lf_body: &str,
    op: &TextEdit,
    display_path: &str,
    index: usize,
) -> Result<Vec<ResolvedSpan>, TextEditError> {
    let lf_old = op.old_text.replace("\r\n", "\n");
    let matches: Vec<(usize, usize)> = lf_body
        .match_indices(&lf_old)
        .map(|(start, matched)| (start, start + matched.len()))
        .collect();

    let count = matches.len();
    if count == 0 {
        return Err(TextEditError::NotFound {
            index,
            path: display_path.to_owned(),
        });
    }
    if !op.replace_all {
        if count > 1 {
            return Err(TextEditError::AmbiguousMatch {
                index,
                count,
                path: display_path.to_owned(),
            });
        }
        if lf_body.rfind(&lf_old) != Some(matches[0].0) {
            return Err(TextEditError::OverlappingMatch {
                index,
                path: display_path.to_owned(),
            });
        }
    }

    let lf_new = op.new_text.replace("\r\n", "\n");
    Ok(matches
        .into_iter()
        .map(|(start, end)| ResolvedSpan {
            start,
            end,
            new_text: lf_new.clone(),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{TextEdit, TextEditError, apply_atomic_edits, validate_edits};

    fn edit(old_text: &str, new_text: &str) -> TextEdit {
        TextEdit {
            old_text: old_text.to_owned(),
            new_text: new_text.to_owned(),
            replace_all: false,
        }
    }

    fn edit_all(old_text: &str, new_text: &str) -> TextEdit {
        TextEdit {
            old_text: old_text.to_owned(),
            new_text: new_text.to_owned(),
            replace_all: true,
        }
    }

    #[test]
    fn text_edit_serde_round_trips_and_denies_unknown_fields() {
        let single = edit("old", "new");
        let single_json = serde_json::to_value(&single).expect("serialize single");
        assert_eq!(single_json, json!({ "old_text": "old", "new_text": "new" }));
        assert_eq!(
            serde_json::from_value::<TextEdit>(single_json).expect("deserialize single"),
            single
        );

        let all = edit_all("old", "new");
        let all_json = serde_json::to_value(&all).expect("serialize replace_all");
        assert_eq!(
            all_json,
            json!({ "old_text": "old", "new_text": "new", "replace_all": true })
        );
        assert_eq!(
            serde_json::from_value::<TextEdit>(all_json).expect("deserialize replace_all"),
            all
        );

        assert!(
            serde_json::from_value::<TextEdit>(json!({
                "old_text": "a",
                "new_text": "b",
                "extra": true
            }))
            .is_err()
        );
    }

    #[test]
    fn text_edit_error_display_and_classification_match_contracts() {
        let cases = [
            (TextEditError::EmptyEdits, true, "edits must not be empty"),
            (
                TextEditError::EmptyOldText { index: 0 },
                true,
                "edits[0].old_text must not be empty",
            ),
            (
                TextEditError::NoOpEdit { index: 2 },
                true,
                "edits[2].new_text must differ from old_text",
            ),
            (
                TextEditError::NotFound {
                    index: 1,
                    path: "src/lib.rs".to_owned(),
                },
                false,
                "edits[1].old_text not found in 'src/lib.rs'",
            ),
            (
                TextEditError::AmbiguousMatch {
                    index: 0,
                    count: 3,
                    path: "src/lib.rs".to_owned(),
                },
                false,
                "edits[0].old_text matched 3 times in 'src/lib.rs'. Provide more context or set replace_all to true",
            ),
            (
                TextEditError::OverlappingMatch {
                    index: 0,
                    path: "overlap.txt".to_owned(),
                },
                false,
                "edits[0].old_text matched multiple overlapping occurrences in 'overlap.txt'. Provide more context or set replace_all to true",
            ),
            (
                TextEditError::OverlappingEdits {
                    path: "overlap.txt".to_owned(),
                },
                false,
                "edits overlap in 'overlap.txt'",
            ),
        ];

        for (err, expected_invalid_args, expected_msg) in cases {
            assert_eq!(err.is_invalid_args(), expected_invalid_args);
            assert_eq!(err.to_string(), expected_msg);
        }
    }

    #[test]
    fn validate_edits_checks_empty_batch_empty_old_text_and_noop() {
        assert_eq!(validate_edits(&[edit("a", "b")]), Ok(()));
        assert_eq!(validate_edits(&[]), Err(TextEditError::EmptyEdits));
        assert_eq!(
            validate_edits(&[edit("a", "b"), edit("", "c")]),
            Err(TextEditError::EmptyOldText { index: 1 })
        );
        assert_eq!(
            validate_edits(&[edit("same", "same")]),
            Err(TextEditError::NoOpEdit { index: 0 })
        );
    }

    #[test]
    fn apply_atomic_edits_handles_single_multi_replace_all_and_bom_crlf() {
        // cspell:ignore ababa
        let single =
            apply_atomic_edits("alpha\nbeta\n", &[edit("beta", "BETA")], "f.txt").expect("single");
        assert_eq!(single, "alpha\nBETA\n");

        let multi = apply_atomic_edits(
            "alpha\nbeta\ngamma\n",
            &[edit("gamma", "GAMMA"), edit("alpha", "ALPHA")],
            "f.txt",
        )
        .expect("multi");
        assert_eq!(multi, "ALPHA\nbeta\nGAMMA\n");

        let swapped = apply_atomic_edits(
            "alpha beta\n",
            &[edit("alpha", "beta"), edit("beta", "alpha")],
            "f.txt",
        )
        .expect("atomic swap");
        assert_eq!(swapped, "beta alpha\n");

        let adjacent = apply_atomic_edits("abcd", &[edit("ab", "AB"), edit("cd", "CD")], "f.txt")
            .expect("adjacent spans");
        assert_eq!(adjacent, "ABCD");

        let replaced_all = apply_atomic_edits("foo bar foo", &[edit_all("foo", "baz")], "f.txt")
            .expect("replace_all");
        assert_eq!(replaced_all, "baz bar baz");

        let overlap_replace_all = apply_atomic_edits("ababa", &[edit_all("aba", "X")], "f.txt")
            .expect("overlapping replace_all");
        assert_eq!(overlap_replace_all, "Xba");

        let crlf_on_lf = apply_atomic_edits("a\nb\nc\n", &[edit("a\r\nb", "x\r\ny")], "lf.txt")
            .expect("crlf edit on lf file");
        assert_eq!(crlf_on_lf, "x\ny\nc\n");

        let bom_crlf = apply_atomic_edits(
            "\u{FEFF}alpha\r\nbeta\r\ngamma\r\n",
            &[edit("alpha\nbeta", "first\nsecond"), edit("gamma", "third")],
            "win.txt",
        )
        .expect("bom crlf");
        assert_eq!(bom_crlf, "\u{FEFF}first\r\nsecond\r\nthird\r\n");
    }

    #[test]
    fn apply_atomic_edits_rejects_invalid_and_precondition_failures() {
        // cspell:ignore ababa
        assert_eq!(
            apply_atomic_edits("hello", &[], "f.txt"),
            Err(TextEditError::EmptyEdits)
        );
        assert_eq!(
            apply_atomic_edits("hello", &[edit("", "x")], "f.txt"),
            Err(TextEditError::EmptyOldText { index: 0 })
        );
        assert_eq!(
            apply_atomic_edits("hello", &[edit("hello", "hello")], "f.txt"),
            Err(TextEditError::NoOpEdit { index: 0 })
        );

        assert_eq!(
            apply_atomic_edits("hello", &[edit("missing", "x")], "f.txt"),
            Err(TextEditError::NotFound {
                index: 0,
                path: "f.txt".to_owned(),
            })
        );
        assert_eq!(
            apply_atomic_edits("dup dup", &[edit("dup", "x")], "f.txt"),
            Err(TextEditError::AmbiguousMatch {
                index: 0,
                count: 2,
                path: "f.txt".to_owned(),
            })
        );
        assert_eq!(
            apply_atomic_edits("ababa", &[edit("aba", "X")], "f.txt"),
            Err(TextEditError::OverlappingMatch {
                index: 0,
                path: "f.txt".to_owned(),
            })
        );
        assert_eq!(
            apply_atomic_edits("aaa", &[edit("aa", "b")], "f.txt"),
            Err(TextEditError::OverlappingMatch {
                index: 0,
                path: "f.txt".to_owned(),
            })
        );
        assert_eq!(
            apply_atomic_edits(
                "alpha beta gamma",
                &[edit("alpha beta", "X"), edit("beta gamma", "Y")],
                "f.txt",
            ),
            Err(TextEditError::OverlappingEdits {
                path: "f.txt".to_owned(),
            })
        );
    }
}
