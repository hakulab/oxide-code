//! Context compaction configuration (`[compaction]` in `config.toml`).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Default context fill percentage that triggers automatic compaction.
pub const DEFAULT_AUTO_COMPACT_PCT: u8 = 85;

/// Default token headroom reserved below a model's context window.
pub const DEFAULT_RESERVE_TOKENS: u64 = 16_384;

/// Default approximate token budget of recent messages kept verbatim after compaction.
pub const DEFAULT_KEEP_RECENT_TOKENS: u64 = 20_000;

const fn default_enabled() -> bool {
    true
}

const fn default_auto_compact_pct() -> u8 {
    DEFAULT_AUTO_COMPACT_PCT
}

const fn default_reserve_tokens() -> u64 {
    DEFAULT_RESERVE_TOKENS
}

const fn default_keep_recent_tokens() -> u64 {
    DEFAULT_KEEP_RECENT_TOKENS
}

/// Policy governing when automatic conversation compaction runs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionMode {
    /// Compact automatically when context fill reaches the effective threshold.
    #[default]
    Auto,
    /// Ask for user confirmation before running automatic compaction.
    Confirm,
    /// Disable automatic compaction and compact only when explicitly requested.
    Manual,
}

/// Conversation compaction settings (`[compaction]` in `config.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompactionConfig {
    /// Whether automatic compaction runs when context fill reaches the effective threshold.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Policy controlling automatic compaction (`auto`, `confirm`, or `manual`).
    #[serde(default)]
    pub mode: CompactionMode,
    /// Percentage of the model context window (`0..=100`) that triggers automatic compaction.
    #[serde(default = "default_auto_compact_pct")]
    pub auto_compact_pct: u8,
    /// Minimum token headroom reserved below the model context window.
    #[serde(default = "default_reserve_tokens")]
    pub reserve_tokens: u64,
    /// Approximate token budget of recent messages preserved verbatim during compaction.
    #[serde(default = "default_keep_recent_tokens")]
    pub keep_recent_tokens: u64,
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
            mode: CompactionMode::default(),
            auto_compact_pct: DEFAULT_AUTO_COMPACT_PCT,
            reserve_tokens: DEFAULT_RESERVE_TOKENS,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            prompt: None,
            prompt_file: None,
            compact_prompt_append: None,
        }
    }
}

impl CompactionConfig {
    /// Returns the effective compaction mode, treating `enabled = false` as [`CompactionMode::Manual`].
    #[must_use]
    pub const fn effective_mode(&self) -> CompactionMode {
        if self.enabled {
            self.mode
        } else {
            CompactionMode::Manual
        }
    }

    /// Returns whether automatic compaction (either unattended or confirmed) is active.
    #[must_use]
    pub const fn auto_compaction_enabled(&self) -> bool {
        !matches!(self.effective_mode(), CompactionMode::Manual)
    }

    /// Computes the token threshold at which automatic compaction triggers for `context_window`.
    ///
    /// Returns the smaller of the percentage limit (`context_window * auto_compact_pct / 100`) and
    /// the reserve limit (`context_window - reserve_tokens`).
    pub fn effective_threshold(&self, context_window: u64) -> u64 {
        let pct = u64::from(self.auto_compact_pct.min(100));
        let pct_limit = context_window.saturating_mul(pct) / 100;
        let reserve_limit = context_window.saturating_sub(self.reserve_tokens);
        pct_limit.min(reserve_limit)
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;
    use crate::config::Config;

    #[test]
    fn defaults_and_effective_threshold() {
        let cfg = CompactionConfig::default();
        assert!(cfg.enabled);
        assert_eq!(cfg.mode, CompactionMode::Auto);
        assert_eq!(cfg.effective_mode(), CompactionMode::Auto);
        assert!(cfg.auto_compaction_enabled());
        assert_eq!(cfg.auto_compact_pct, DEFAULT_AUTO_COMPACT_PCT);
        assert_eq!(cfg.reserve_tokens, DEFAULT_RESERVE_TOKENS);
        assert_eq!(cfg.keep_recent_tokens, DEFAULT_KEEP_RECENT_TOKENS);
        assert!(cfg.prompt.is_none());
        assert!(cfg.prompt_file.is_none());
        assert!(cfg.compact_prompt_append.is_none());

        // 200_000 * 85% = 170_000 < 200_000 - 16_384 = 183_616
        assert_eq!(cfg.effective_threshold(200_000), 170_000);
        // 32_768 * 85% = 27_852 > 32_768 - 16_384 = 16_384
        assert_eq!(cfg.effective_threshold(32_768), 16_384);
        // Reserve larger than window saturates at 0.
        assert_eq!(cfg.effective_threshold(8_000), 0);
        // Percentages above 100 are clamped to 100.
        let clamped = CompactionConfig {
            auto_compact_pct: 150,
            reserve_tokens: 1_000,
            ..CompactionConfig::default()
        };
        assert_eq!(clamped.effective_threshold(10_000), 9_000);
    }

    #[test]
    fn parses_merges_and_rejects_unknown_fields() {
        let raw = indoc! {r#"
            [compaction]
            enabled = false
            mode = "confirm"
            auto_compact_pct = 75
            reserve_tokens = 8192
            keep_recent_tokens = 12000
            prompt = "Summarize concisely."
            prompt_file = "/tmp/compact.md"
            compact_prompt_append = "Preserve exact error traces."
        "#};

        let cfg = Config::from_toml(raw).unwrap();
        assert!(!cfg.compaction.enabled);
        assert_eq!(cfg.compaction.mode, CompactionMode::Confirm);
        assert_eq!(cfg.compaction.effective_mode(), CompactionMode::Manual);
        assert!(!cfg.compaction.auto_compaction_enabled());
        assert_eq!(cfg.compaction.auto_compact_pct, 75);
        assert_eq!(cfg.compaction.reserve_tokens, 8_192);
        assert_eq!(cfg.compaction.keep_recent_tokens, 12_000);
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

        let mut base = Config::default();
        base.merge(cfg);
        assert!(!base.compaction.enabled);
        assert_eq!(base.compaction.mode, CompactionMode::Confirm);
        assert_eq!(base.compaction.auto_compact_pct, 75);
        assert_eq!(base.compaction.reserve_tokens, 8_192);
        assert_eq!(base.compaction.keep_recent_tokens, 12_000);
        assert_eq!(
            base.compaction.compact_prompt_append.as_deref(),
            Some("Preserve exact error traces.")
        );

        let confirm_cfg = CompactionConfig {
            mode: CompactionMode::Confirm,
            ..CompactionConfig::default()
        };
        assert_eq!(confirm_cfg.effective_mode(), CompactionMode::Confirm);
        assert!(confirm_cfg.auto_compaction_enabled());

        let manual_cfg = CompactionConfig {
            mode: CompactionMode::Manual,
            ..CompactionConfig::default()
        };
        assert_eq!(manual_cfg.effective_mode(), CompactionMode::Manual);
        assert!(!manual_cfg.auto_compaction_enabled());

        let bad = indoc! {"
            [compaction]
            unknown_key = 1
        "};
        assert!(Config::from_toml(bad).is_err());
    }
}
