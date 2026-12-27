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
