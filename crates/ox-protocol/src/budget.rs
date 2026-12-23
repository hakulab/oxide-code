//! Fair water-filling budget allocation and UTF-8-safe truncation helpers.

/// Allocates `total_budget` across items with the given `lengths` using fair water-filling.
///
/// Items whose length is at most the current fair share receive their full length, and any unused
/// budget is redistributed equally among the remaining oversized items. Remainder units from
/// integer division are assigned one per item in original index order.
pub fn allocate_fair_budgets(lengths: &[usize], total_budget: usize) -> Vec<usize> {
    if lengths.is_empty() {
        return Vec::new();
    }

    let mut allocations = vec![0usize; lengths.len()];
    let mut remaining: Vec<usize> = (0..lengths.len()).collect();
    let mut budget = total_budget;

    while !remaining.is_empty() && budget > 0 {
        let fair_share = budget / remaining.len();
        let mut next_remaining = Vec::with_capacity(remaining.len());
        let mut settled_any = false;

        for &idx in &remaining {
            if lengths[idx] <= fair_share {
                allocations[idx] = lengths[idx];
                budget -= lengths[idx];
                settled_any = true;
            } else {
                next_remaining.push(idx);
            }
        }

        if !settled_any {
            let remainder = budget % remaining.len();
            for (pos, &idx) in remaining.iter().enumerate() {
                allocations[idx] = fair_share + usize::from(pos < remainder);
            }
            break;
        }

        remaining = next_remaining;
    }

    allocations
}

/// Truncates `text` to at most `max_chars` Unicode scalar values, appending `marker` when
/// truncation occurs.
///
/// If `text` already fits within `max_chars`, it is returned unchanged. If `max_chars` is smaller
/// than or equal to `marker`'s character length, the returned string contains the first `max_chars`
/// characters of `marker`.
pub fn truncate_chars_with_marker(text: &str, max_chars: usize, marker: &str) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }

    let marker_chars = marker.chars().count();
    if max_chars <= marker_chars {
        return marker.chars().take(max_chars).collect();
    }

    let keep = max_chars - marker_chars;
    let byte_end = text
        .char_indices()
        .nth(keep)
        .map_or(text.len(), |(idx, _)| idx);

    let mut out = String::with_capacity(byte_end + marker.len());
    out.push_str(&text[..byte_end]);
    out.push_str(marker);
    out
}

#[cfg(test)]
mod tests {
    use super::{allocate_fair_budgets, truncate_chars_with_marker};

    #[test]
    fn allocate_fair_budgets_cases() {
        let cases: [(&str, &[usize], usize, &[usize]); 8] = [
            ("empty inputs", &[], 100, &[]),
            ("zero budget", &[10, 20, 30], 0, &[0, 0, 0]),
            ("exact budget fit", &[5, 10, 15], 30, &[5, 10, 15]),
            ("surplus budget", &[5, 10, 15], 100, &[5, 10, 15]),
            (
                "redistributes unused share",
                &[10, 100, 100],
                90,
                &[10, 40, 40],
            ),
            (
                "multi-round redistribution",
                &[5, 25, 100, 100],
                100,
                &[5, 25, 35, 35],
            ),
            (
                "deterministic tie break by index",
                &[10, 10, 10],
                5,
                &[2, 2, 1],
            ),
            (
                "zero-length item skipped in tie break",
                &[0, 100],
                1,
                &[0, 1],
            ),
        ];

        for (label, lengths, budget, expected) in cases {
            assert_eq!(
                allocate_fair_budgets(lengths, budget),
                expected,
                "case `{label}`"
            );
        }
    }

    #[test]
    fn truncate_chars_with_marker_cases() {
        let cases = [
            ("exact fit unchanged", "hello", 5, "\n[truncated]", "hello"),
            (
                "under limit unchanged",
                "hello",
                10,
                "\n[truncated]",
                "hello",
            ),
            (
                "utf-8 boundary with marker",
                "你好世界再见",
                5,
                "...",
                "你好...",
            ),
            ("limit shorter than marker", "abcdef", 2, "...", ".."),
            ("zero limit returns empty", "abcdef", 0, "...", ""),
        ];

        for (label, text, max_chars, marker, expected) in cases {
            let truncated = truncate_chars_with_marker(text, max_chars, marker);
            assert_eq!(truncated, expected, "case `{label}`");
            assert!(
                truncated.chars().count() <= max_chars,
                "case `{label}` exceeded max_chars {max_chars}"
            );
        }
    }
}
