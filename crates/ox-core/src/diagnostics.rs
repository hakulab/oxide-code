//! Shared diagnostic and internal-bug reporting messages.

use std::borrow::Cow;
use std::path::Path;

/// GitHub issues URL shown in internal-bug guidance.
pub const ISSUES_URL: &str = "https://github.com/hakulab/oxide-code/issues";

/// Default log filename used when a resolved log file path is unavailable.
const DEFAULT_LOG_FILENAME: &str = "ox.log";

/// Formats user-facing guidance for reporting an unexpected internal `ox` bug.
///
/// Uses `log_path` when provided, falling back to `ox.log`.
#[must_use]
pub fn format_internal_bug_hint(log_path: Option<&Path>) -> String {
    let target = log_path.map_or_else(
        || Cow::Borrowed(DEFAULT_LOG_FILENAME),
        |path| Cow::Owned(path.display().to_string()),
    );
    format!(
        "This looks like an internal ox bug. Check {target} and run /feedback (or open an issue at {ISSUES_URL}) to report it."
    )
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{ISSUES_URL, format_internal_bug_hint};

    #[test]
    fn internal_bug_hint_uses_explicit_log_path_or_default_filename() {
        let with_path = format_internal_bug_hint(Some(Path::new("/home/u/.state/ox/logs/ox.log")));
        assert_eq!(
            with_path,
            format!(
                "This looks like an internal ox bug. Check /home/u/.state/ox/logs/ox.log and run /feedback (or open an issue at {ISSUES_URL}) to report it."
            )
        );

        let without_path = format_internal_bug_hint(None);
        assert_eq!(
            without_path,
            format!(
                "This looks like an internal ox bug. Check ox.log and run /feedback (or open an issue at {ISSUES_URL}) to report it."
            )
        );
    }
}
