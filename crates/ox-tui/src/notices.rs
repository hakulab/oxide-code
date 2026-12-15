//! Keyed notice store for transient and persistent TUI status pills.

use std::time::{Duration, Instant};

/// Visual severity and display priority for a [`Notice`].
///
/// Ordered from lowest to highest priority (`Error > Warn > Info`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum NoticeSeverity {
    /// Informational or transient feedback notice.
    Info,
    /// Non-fatal warning or degraded service notice.
    Warn,
    /// Failure or unavailable resource notice.
    Error,
}

/// Expiration policy for a [`Notice`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLifetime {
    /// Automatically pruned once `expires_at` is reached.
    Transient {
        /// Monotonic timestamp at which this notice expires.
        expires_at: Instant,
    },
    /// Remains active until explicitly removed or replaced.
    Persistent,
}

/// A single keyed status or warning pill displayed in the TUI notice bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// Stable deduplication key (for example `"quit.pending"` or `"plugin.unavailable"`).
    pub key: String,
    /// Display priority and styling severity.
    pub severity: NoticeSeverity,
    /// Primary single-line status message.
    pub message: String,
    /// Whether to render an animated spinner prefix instead of a static severity glyph.
    pub spinner: bool,
    /// Whether this notice takes display priority over non-urgent notices regardless of severity
    /// (for example interactive double-press quit confirmation).
    pub urgent: bool,
    /// Optional secondary hint rendered after the message (for example `"/plugin reload"`).
    pub action_hint: Option<String>,
    /// Expiration policy for this notice.
    pub lifetime: NoticeLifetime,
}

impl Notice {
    /// Creates a persistent, non-spinning notice with no action hint.
    #[must_use]
    pub fn new(
        key: impl Into<String>,
        severity: NoticeSeverity,
        message: impl Into<String>,
    ) -> Self {
        Self {
            key: key.into(),
            severity,
            message: message.into(),
            spinner: false,
            urgent: false,
            action_hint: None,
            lifetime: NoticeLifetime::Persistent,
        }
    }

    /// Sets whether this notice displays an animated spinner indicator.
    #[must_use]
    pub const fn with_spinner(mut self, spinner: bool) -> Self {
        self.spinner = spinner;
        self
    }

    /// Marks this notice as urgent so it surfaces ahead of non-urgent notices regardless of
    /// severity.
    #[must_use]
    pub const fn with_urgent(mut self, urgent: bool) -> Self {
        self.urgent = urgent;
        self
    }

    /// Attaches a secondary action hint rendered after the primary message.
    #[must_use]
    pub fn with_action_hint(mut self, hint: impl Into<String>) -> Self {
        self.action_hint = Some(hint.into());
        self
    }

    /// Marks this notice as transient, expiring at `expires_at`.
    #[must_use]
    pub const fn transient_until(mut self, expires_at: Instant) -> Self {
        self.lifetime = NoticeLifetime::Transient { expires_at };
        self
    }

    /// Marks this notice as transient, expiring after `ttl` from `now`.
    #[must_use]
    pub fn transient_for(mut self, now: Instant, ttl: Duration) -> Self {
        self.lifetime = NoticeLifetime::Transient {
            expires_at: now + ttl,
        };
        self
    }
}

/// Keyed store of active transient and persistent notices for the TUI notice bar.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct NoticeCenter {
    entries: Vec<Notice>,
}

impl NoticeCenter {
    /// Creates an empty [`NoticeCenter`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Inserts or replaces the notice with `notice.key`, refreshing its recency order.
    pub fn upsert(&mut self, notice: Notice) {
        self.entries.retain(|existing| existing.key != notice.key);
        self.entries.push(notice);
    }

    /// Removes the notice matching `key`, returning `true` when one was present.
    pub fn remove(&mut self, key: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|existing| existing.key != key);
        self.entries.len() != before
    }

    /// Removes all notices whose key starts with `prefix`, returning the number removed.
    pub fn remove_prefix(&mut self, prefix: &str) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|existing| !existing.key.starts_with(prefix));
        before - self.entries.len()
    }

    /// Returns the active notice matching `key`, if any.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Notice> {
        self.entries.iter().find(|existing| existing.key == key)
    }

    /// Removes all transient notices whose `expires_at <= now`, returning `true` if any expired.
    pub fn prune_expired(&mut self, now: Instant) -> bool {
        let before = self.entries.len();
        self.entries.retain(|notice| match notice.lifetime {
            NoticeLifetime::Persistent => true,
            NoticeLifetime::Transient { expires_at } => now < expires_at,
        });
        self.entries.len() != before
    }

    /// Returns the earliest expiration timestamp among active transient notices, if any.
    #[must_use]
    pub fn next_expiry(&self) -> Option<Instant> {
        self.entries
            .iter()
            .filter_map(|notice| match notice.lifetime {
                NoticeLifetime::Transient { expires_at } => Some(expires_at),
                NoticeLifetime::Persistent => None,
            })
            .min()
    }

    /// Returns `true` when at least one active notice requests a spinner animation.
    #[must_use]
    pub fn has_spinner(&self) -> bool {
        self.entries.iter().any(|notice| notice.spinner)
    }

    /// Returns `true` when no notices are active.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the number of active notices.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns the highest-priority active notice (urgent before non-urgent, then
    /// `Error > Warn > Info`), breaking ties in favor of the most recently updated entry.
    #[must_use]
    pub fn primary(&self) -> Option<&Notice> {
        self.entries
            .iter()
            .max_by_key(|notice| (notice.urgent, notice.severity))
    }

    /// Iterates over all active notices in recency order (oldest to newest).
    pub fn iter(&self) -> impl Iterator<Item = &Notice> {
        self.entries.iter()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{Notice, NoticeCenter, NoticeSeverity};

    #[test]
    fn primary_orders_by_severity_and_breaks_ties_by_recency() {
        let mut center = NoticeCenter::new();
        assert!(center.is_empty());
        assert_eq!(center.primary(), None);

        center.upsert(Notice::new("info.one", NoticeSeverity::Info, "first info"));
        center.upsert(Notice::new("info.two", NoticeSeverity::Info, "second info"));
        assert_eq!(
            center.primary().map(|n| n.key.as_str()),
            Some("info.two"),
            "most recently updated notice should win ties"
        );

        center.upsert(Notice::new("warn.one", NoticeSeverity::Warn, "warning"));
        assert_eq!(center.primary().map(|n| n.key.as_str()), Some("warn.one"));

        center.upsert(Notice::new("err.one", NoticeSeverity::Error, "failure"));
        assert_eq!(center.primary().map(|n| n.key.as_str()), Some("err.one"));

        center.upsert(Notice::new("warn.two", NoticeSeverity::Warn, "newer warn"));
        assert_eq!(
            center.primary().map(|n| n.key.as_str()),
            Some("err.one"),
            "higher severity must beat newer lower-severity notice"
        );

        center
            .upsert(Notice::new("urgent.warn", NoticeSeverity::Warn, "confirm").with_urgent(true));
        assert_eq!(
            center.primary().map(|n| n.key.as_str()),
            Some("urgent.warn"),
            "urgent notice must surface ahead of non-urgent error notices"
        );
    }

    #[test]
    fn upsert_deduplicates_by_key_and_remove_clears_entries() {
        let mut center = NoticeCenter::new();

        center.upsert(Notice::new("plugin.a", NoticeSeverity::Warn, "degraded"));
        center.upsert(Notice::new("plugin.b", NoticeSeverity::Warn, "slow"));
        assert_eq!(center.len(), 2);

        center.upsert(Notice::new(
            "plugin.a",
            NoticeSeverity::Warn,
            "still degraded",
        ));
        assert_eq!(center.len(), 2);
        assert_eq!(
            center
                .primary()
                .map(|n| (n.key.as_str(), n.message.as_str())),
            Some(("plugin.a", "still degraded")),
            "re-upserting an existing key should refresh its recency"
        );

        assert!(center.remove("plugin.b"));
        assert!(!center.remove("plugin.b"));
        assert_eq!(center.len(), 1);
        assert_eq!(center.remove_prefix("plugin."), 1);
        assert!(center.is_empty());
    }

    #[test]
    fn prune_expired_and_next_expiry_handle_transient_and_persistent_notices() {
        let base = Instant::now();
        let mut center = NoticeCenter::new();

        center.upsert(Notice::new("persist", NoticeSeverity::Error, "stays"));
        center.upsert(
            Notice::new("later", NoticeSeverity::Info, "later")
                .transient_for(base, Duration::from_secs(5)),
        );
        center.upsert(
            Notice::new("sooner", NoticeSeverity::Warn, "sooner")
                .transient_for(base, Duration::from_secs(2)),
        );

        assert_eq!(center.next_expiry(), Some(base + Duration::from_secs(2)));
        assert!(!center.prune_expired(base + Duration::from_secs(1)));
        assert_eq!(center.len(), 3);

        assert!(center.prune_expired(base + Duration::from_secs(2)));
        assert_eq!(center.len(), 2);
        assert_eq!(center.get("sooner"), None);
        assert_eq!(center.next_expiry(), Some(base + Duration::from_secs(5)));

        assert!(center.prune_expired(base + Duration::from_secs(6)));
        assert_eq!(center.len(), 1);
        assert_eq!(center.next_expiry(), None);
        assert_eq!(center.primary().map(|n| n.key.as_str()), Some("persist"));
    }

    #[test]
    fn has_spinner_tracks_active_spinning_notices() {
        let mut center = NoticeCenter::new();
        assert!(!center.has_spinner());

        center.upsert(Notice::new("idle", NoticeSeverity::Info, "static"));
        assert!(!center.has_spinner());

        center.upsert(
            Notice::new("restarting", NoticeSeverity::Warn, "restarting").with_spinner(true),
        );
        assert!(center.has_spinner());

        center.upsert(Notice::new("restarting", NoticeSeverity::Warn, "done"));
        assert!(!center.has_spinner());
    }
}
