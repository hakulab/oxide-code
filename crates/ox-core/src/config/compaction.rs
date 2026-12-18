//! Context compaction configuration (`[compaction]` in `config.toml`).

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, de};

/// Default context fill percentage that triggers automatic compaction.
pub const DEFAULT_AUTO_COMPACT_PCT: u8 = 80;

/// Default maximum absolute token threshold for automatic compaction (`0` disables the ceiling).
pub const DEFAULT_THRESHOLD_TOKENS: u64 = 400_000;

/// Default token headroom reserved below a model's context window.
pub const DEFAULT_RESERVE_TOKENS: u64 = 16_384;

/// Default approximate token budget of recent messages kept verbatim after compaction.
pub const DEFAULT_KEEP_RECENT_TOKENS: u64 = 20_000;

/// Default maximum number of automatic compaction attempts before giving up.
pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;

const fn default_enabled() -> bool {
    true
}

const fn default_auto_compact_pct() -> u8 {
    DEFAULT_AUTO_COMPACT_PCT
}

const fn default_threshold_tokens() -> u64 {
    DEFAULT_THRESHOLD_TOKENS
}

const fn default_reserve_tokens() -> u64 {
    DEFAULT_RESERVE_TOKENS
}

const fn default_keep_recent_tokens() -> u64 {
    DEFAULT_KEEP_RECENT_TOKENS
}

const fn default_max_attempts() -> u32 {
    DEFAULT_MAX_ATTEMPTS
}

fn deserialize_auto_compact_pct<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: Deserializer<'de>,
{
    let value = u8::deserialize(deserializer)?;
    if value > 100 {
        return Err(de::Error::custom(
            "auto_compact_pct must be between 0 and 100",
        ));
    }
    Ok(value)
}

fn deserialize_max_attempts<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    let value = u32::deserialize(deserializer)?;
    if value == 0 {
        return Err(de::Error::custom("max_attempts must be at least 1"));
    }
    Ok(value)
}

/// Conversation compaction settings (`[compaction]` in `config.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompactionConfig {
    /// Whether automatic compaction runs when context fill reaches the effective threshold.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Percentage of the model context window (`0..=100`) that triggers automatic compaction.
    #[serde(
        default = "default_auto_compact_pct",
        deserialize_with = "deserialize_auto_compact_pct"
    )]
    pub auto_compact_pct: u8,
    /// Maximum absolute token threshold for automatic compaction (`0` disables the ceiling).
    #[serde(default = "default_threshold_tokens")]
    pub threshold_tokens: u64,
    /// Minimum token headroom reserved below the model context window.
    #[serde(default = "default_reserve_tokens")]
    pub reserve_tokens: u64,
    /// Approximate token budget of recent messages preserved verbatim during compaction.
    #[serde(default = "default_keep_recent_tokens")]
    pub keep_recent_tokens: u64,
    /// Maximum number of automatic compaction attempts before pausing for the run (`>= 1`).
    #[serde(
        default = "default_max_attempts",
        deserialize_with = "deserialize_max_attempts"
    )]
    pub max_attempts: u32,
    /// Optional idle duration in seconds after which interactive sessions run automatic compaction
    /// once per idle window when history exceeds `keep_recent_tokens`. `None` (or `0`) disables
    /// idle auto-compaction.
    pub idle_timeout_secs: Option<u64>,
    /// Optional inline summarization prompt overriding the built-in compaction template.
    pub prompt: Option<String>,
    /// Optional path to a summarization prompt file overriding `prompt` and the built-in template.
    pub prompt_file: Option<PathBuf>,
    /// Optional instructions appended after the resolved compaction prompt template.
    pub compact_prompt_append: Option<String>,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            enabled: default_enabled(),
            auto_compact_pct: DEFAULT_AUTO_COMPACT_PCT,
            threshold_tokens: DEFAULT_THRESHOLD_TOKENS,
            reserve_tokens: DEFAULT_RESERVE_TOKENS,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            idle_timeout_secs: None,
            prompt: None,
            prompt_file: None,
            compact_prompt_append: None,
        }
    }
}

impl CompactionConfig {
    /// Returns the effective idle auto-compaction timeout, treating `Some(0)` as disabled.
    #[must_use]
    pub fn effective_idle_timeout(&self) -> Option<Duration> {
        self.idle_timeout_secs
            .filter(|&secs| secs > 0)
            .map(Duration::from_secs)
    }

    /// Returns the effective maximum attempt count, clamping `0` to `1`.
    #[must_use]
    pub const fn effective_max_attempts(&self) -> u32 {
        if self.max_attempts == 0 {
            1
        } else {
            self.max_attempts
        }
    }

    /// Computes the token threshold at which automatic compaction triggers for `context_window`.
    ///
    /// Returns the smaller of the percentage limit (`context_window * auto_compact_pct / 100`) and
    /// the reserve limit (`context_window - reserve_tokens`), further capped by `threshold_tokens`
    /// when `threshold_tokens > 0`.
    pub fn effective_threshold(&self, context_window: u64) -> u64 {
        let pct = u64::from(self.auto_compact_pct.min(100));
        let pct_limit = context_window.saturating_mul(pct) / 100;
        let reserve_limit = context_window.saturating_sub(self.reserve_tokens);
        let threshold = pct_limit.min(reserve_limit);
        if self.threshold_tokens > 0 {
            threshold.min(self.threshold_tokens)
        } else {
            threshold
        }
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;
    use crate::config::Config;

    #[test]
    fn effective_threshold_and_max_attempts() {
        let cfg = CompactionConfig::default();
        assert_eq!(cfg.effective_max_attempts(), 3);

        assert_eq!(cfg.effective_threshold(1_000_000), 400_000);
        assert_eq!(cfg.effective_threshold(200_000), 160_000);
        assert_eq!(cfg.effective_threshold(32_768), 16_384);
        assert_eq!(cfg.effective_threshold(8_000), 0);

        let uncapped = CompactionConfig {
            threshold_tokens: 0,
            ..CompactionConfig::default()
        };
        assert_eq!(uncapped.effective_threshold(1_000_000), 800_000);
        assert_eq!(uncapped.effective_threshold(200_000), 160_000);

        let clamped = CompactionConfig {
            auto_compact_pct: 150,
            reserve_tokens: 1_000,
            max_attempts: 0,
            ..CompactionConfig::default()
        };
        assert_eq!(clamped.effective_threshold(10_000), 9_000);
        assert_eq!(clamped.effective_max_attempts(), 1);
    }

    #[test]
    fn parses_merges_and_validates_fields() {
        let raw = indoc! {r#"
            [compaction]
            enabled = false
            auto_compact_pct = 75
            threshold_tokens = 250000
            reserve_tokens = 8192
            keep_recent_tokens = 12000
            max_attempts = 5
            idle_timeout_secs = 900
            prompt = "Summarize concisely."
            prompt_file = "/tmp/compact.md"
            compact_prompt_append = "Preserve exact error traces."
        "#};

        let cfg = Config::from_toml(raw).unwrap();
        assert!(!cfg.compaction.enabled);
        assert_eq!(cfg.compaction.auto_compact_pct, 75);
        assert_eq!(cfg.compaction.threshold_tokens, 250_000);
        assert_eq!(cfg.compaction.reserve_tokens, 8_192);
        assert_eq!(cfg.compaction.keep_recent_tokens, 12_000);
        assert_eq!(cfg.compaction.max_attempts, 5);
        assert_eq!(cfg.compaction.idle_timeout_secs, Some(900));
        assert_eq!(
            cfg.compaction.effective_idle_timeout(),
            Some(Duration::from_mins(15))
        );
        assert_eq!(
            cfg.compaction.prompt.as_deref(),
            Some("Summarize concisely.")
        );
        assert_eq!(
            cfg.compaction.prompt_file,
            Some(PathBuf::from("/tmp/compact.md"))
        );
        assert_eq!(
            cfg.compaction.compact_prompt_append.as_deref(),
            Some("Preserve exact error traces.")
        );

        assert_eq!(CompactionConfig::default().idle_timeout_secs, None);
        assert_eq!(CompactionConfig::default().effective_idle_timeout(), None);
        let disabled_idle = CompactionConfig {
            idle_timeout_secs: Some(0),
            ..CompactionConfig::default()
        };
        assert_eq!(disabled_idle.effective_idle_timeout(), None);

        for (label, invalid) in [
            (
                "auto_compact_pct > 100",
                indoc! {"
                    [compaction]
                    auto_compact_pct = 101
                "},
            ),
            (
                "zero max_attempts",
                indoc! {"
                    [compaction]
                    max_attempts = 0
                "},
            ),
            (
                "unknown key",
                indoc! {"
                    [compaction]
                    unknown_key = 1
                "},
            ),
        ] {
            assert!(
                Config::from_toml(invalid).is_err(),
                "case `{label}` should fail to parse"
            );
        }
    }
}
