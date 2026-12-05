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
    use super::*;

    #[test]
    fn allocate_fair_budgets_handles_empty_and_zero_budget() {
        assert_eq!(allocate_fair_budgets(&[], 100), Vec::<usize>::new());
        assert_eq!(allocate_fair_budgets(&[10, 20, 30], 0), vec![0, 0, 0]);
    }

    #[test]
    fn allocate_fair_budgets_grants_full_lengths_when_within_budget() {
        assert_eq!(allocate_fair_budgets(&[5, 10, 15], 30), vec![5, 10, 15]);
        assert_eq!(allocate_fair_budgets(&[5, 10, 15], 100), vec![5, 10, 15]);
    }

    #[test]
    fn allocate_fair_budgets_redistributes_unused_share_from_small_items() {
        assert_eq!(allocate_fair_budgets(&[10, 100, 100], 90), vec![10, 40, 40]);
        assert_eq!(
            allocate_fair_budgets(&[5, 25, 100, 100], 100),
            vec![5, 25, 35, 35]
        );
    }

    #[test]
    fn allocate_fair_budgets_breaks_ties_deterministically_by_index() {
        assert_eq!(allocate_fair_budgets(&[10, 10, 10], 5), vec![2, 2, 1]);
        assert_eq!(allocate_fair_budgets(&[0, 100], 1), vec![0, 1]);
    }

    #[test]
    fn truncate_chars_with_marker_preserves_short_strings() {
        assert_eq!(
            truncate_chars_with_marker("hello", 5, "\n[truncated]"),
            "hello"
        );
        assert_eq!(
            truncate_chars_with_marker("hello", 10, "\n[truncated]"),
            "hello"
        );
    }

    #[test]
    fn truncate_chars_with_marker_respects_utf8_boundaries_and_small_limits() {
        let text = "你好世界再见";
        let truncated = truncate_chars_with_marker(text, 5, "...");
        assert_eq!(truncated, "你好...");
        assert_eq!(truncated.chars().count(), 5);

        assert_eq!(truncate_chars_with_marker("abcdef", 2, "..."), "..");
        assert_eq!(truncate_chars_with_marker("abcdef", 0, "..."), "");
    }
}
