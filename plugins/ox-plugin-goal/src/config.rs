//! Layered TOML and inline configuration for `ox-plugin-goal`.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use ox_protocol::plugin::ReasoningEffort;
use serde::{Deserialize, Serialize};

/// Default cooldown delay in seconds before invoking the goal verifier.
pub const DEFAULT_COOLDOWN_SECS: u64 = 5;

/// Default upper bound in seconds for exponential backoff after verifier errors.
pub const DEFAULT_MAX_BACKOFF_SECS: u64 = 300;

/// Default maximum `Stop` hook blocks allowed by the single-turn completeness gate.
pub const DEFAULT_COMPLETENESS_MAX_STOP_BLOCKS: usize = 3;

/// Configuration for the opt-in single-turn completeness gate on `Stop`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompletenessGateConfig {
    /// Whether the single-turn completeness gate is active when no session goal is running.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Optional host `[profiles]` name for the completeness gate (mutually exclusive with `model`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Optional model key or wire ID for the completeness gate (mutually exclusive with `profile`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional reasoning effort override for the completeness gate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Optional maximum output tokens for the completeness gate completion.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Optional wall-clock timeout in milliseconds for the completeness gate completion.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Maximum number of `Stop` blocks permitted per run before failing open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_stop_blocks: Option<usize>,
    /// Optional extra instructions appended to the built-in completeness gate prompt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// Optional custom system prompt for the completeness gate verifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
}

impl CompletenessGateConfig {
    /// Returns `true` when the completeness gate is enabled.
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(false)
    }

    /// Returns the effective `max_stop_blocks` bound.
    pub fn effective_max_stop_blocks(&self) -> usize {
        self.max_stop_blocks
            .unwrap_or(DEFAULT_COMPLETENESS_MAX_STOP_BLOCKS)
    }

    /// Validates mutually exclusive fields and bounds.
    pub fn validate(&self) -> Result<()> {
        if self.profile.is_some() && self.model.is_some() {
            bail!("completeness_gate cannot set both `profile` and `model`");
        }
        if let Some(max_tokens) = self.max_tokens
            && max_tokens == 0
        {
            bail!("completeness_gate.max_tokens must be at least 1");
        }
        Ok(())
    }

    /// Applies any explicitly set fields from `other` onto `self`.
    pub fn merge_override(&mut self, other: Self) {
        if other.enabled.is_some() {
            self.enabled = other.enabled;
        }
        if other.profile.is_some() {
            self.profile = other.profile;
            self.model = None;
        }
        if other.model.is_some() {
            self.model = other.model;
            self.profile = None;
        }
        if other.reasoning_effort.is_some() {
            self.reasoning_effort = other.reasoning_effort;
        }
        if other.max_tokens.is_some() {
            self.max_tokens = other.max_tokens;
        }
        if other.timeout_ms.is_some() {
            self.timeout_ms = other.timeout_ms;
        }
        if other.max_stop_blocks.is_some() {
            self.max_stop_blocks = other.max_stop_blocks;
        }
        if other.prompt.is_some() {
            self.prompt = other.prompt;
        }
        if other.system.is_some() {
            self.system = other.system;
        }
    }
}

/// Top-level configuration for `ox-plugin-goal`, loaded from `goal.toml` or `[[plugins]].config`.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalConfig {
    /// Optional default maximum verification rounds per goal run (`None` means unlimited).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_rounds: Option<u32>,
    /// Optional default maximum wall-clock duration in seconds per goal run (`None` means
    /// unlimited).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_duration_secs: Option<u64>,
    /// Optional default maximum cumulative session cost in USD per goal run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
    /// Default verifier model key or wire ID (mutually exclusive with `verifier_profile`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verifier_model: Option<String>,
    /// Default verifier host `[profiles]` name (mutually exclusive with `verifier_model`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verifier_profile: Option<String>,
    /// Optional reasoning effort override for goal verifier calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verifier_reasoning_effort: Option<ReasoningEffort>,
    /// Optional maximum output tokens for goal verifier calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verifier_max_tokens: Option<u32>,
    /// Optional wall-clock timeout in milliseconds for goal verifier calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verifier_timeout_ms: Option<u64>,
    /// Optional extra instructions appended to the built-in goal verifier prompt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verifier_prompt: Option<String>,
    /// Optional custom system prompt for the multi-round goal verifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verifier_system: Option<String>,
    /// Cooldown delay in seconds before invoking the goal verifier on `Stop`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_secs: Option<u64>,
    /// Upper bound in seconds for exponential backoff after consecutive verifier errors.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_backoff_secs: Option<u64>,
    /// Optional directory override for per-session goal state files (ignored in project overlays).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_dir: Option<PathBuf>,
    /// Opt-in single-turn completeness gate evaluated when no session goal is active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completeness_gate: Option<CompletenessGateConfig>,
}

impl GoalConfig {
    /// Parses a [`GoalConfig`] from a TOML string and validates it.
    pub fn from_toml_str(raw: &str) -> Result<Self> {
        let cfg: Self = toml::from_str(raw).context("failed to parse goal.toml configuration")?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Reads and parses a [`GoalConfig`] from `path`.
    pub fn from_file(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read goal config {}", path.display()))?;
        Self::from_toml_str(&raw)
            .with_context(|| format!("invalid goal config in {}", path.display()))
    }

    /// Loads and layers multiple configuration files in order.
    pub fn from_files(paths: &[PathBuf]) -> Result<Self> {
        let mut combined = Self::default();
        for path in paths {
            let layer = Self::from_file(path)?;
            combined.merge_override(layer);
        }
        combined.validate()?;
        Ok(combined)
    }

    /// Validates mutually exclusive fields and numeric bounds.
    pub fn validate(&self) -> Result<()> {
        if self.verifier_model.is_some() && self.verifier_profile.is_some() {
            bail!("goal config cannot set both `verifier_model` and `verifier_profile`");
        }
        if let Some(max_rounds) = self.max_rounds
            && max_rounds == 0
        {
            bail!("goal config `max_rounds` must be at least 1");
        }
        if let Some(max_duration) = self.max_duration_secs
            && max_duration == 0
        {
            bail!("goal config `max_duration_secs` must be at least 1");
        }
        if let Some(max_cost) = self.max_cost_usd
            && (!max_cost.is_finite() || max_cost < 0.0)
        {
            bail!("goal config `max_cost_usd` must be a finite non-negative number");
        }
        if let Some(max_tokens) = self.verifier_max_tokens
            && max_tokens == 0
        {
            bail!("goal config `verifier_max_tokens` must be at least 1");
        }
        if let Some(gate) = &self.completeness_gate {
            gate.validate()?;
        }
        Ok(())
    }

    /// Applies any explicitly set fields from a Layer 1 override `other` onto `self`.
    pub fn merge_override(&mut self, other: Self) {
        if other.max_rounds.is_some() {
            self.max_rounds = other.max_rounds;
        }
        if other.max_duration_secs.is_some() {
            self.max_duration_secs = other.max_duration_secs;
        }
        if other.max_cost_usd.is_some() {
            self.max_cost_usd = other.max_cost_usd;
        }
        self.merge_shared_fields(&other);
        if other.state_dir.is_some() {
            self.state_dir = other.state_dir;
        }
        if let Some(other_gate) = other.completeness_gate {
            match &mut self.completeness_gate {
                Some(gate) => gate.merge_override(other_gate),
                None => self.completeness_gate = Some(other_gate),
            }
        }
    }

    /// Applies a Layer 2 project overlay onto `self` without weakening global budget caps or
    /// overriding `state_dir`.
    pub fn merge_overlay(&mut self, overlay: Self) {
        if let Some(overlay_rounds) = overlay.max_rounds {
            self.max_rounds = Some(match self.max_rounds {
                Some(base_rounds) => base_rounds.min(overlay_rounds),
                None => overlay_rounds,
            });
        }
        if let Some(overlay_duration) = overlay.max_duration_secs {
            self.max_duration_secs = Some(match self.max_duration_secs {
                Some(base_duration) => base_duration.min(overlay_duration),
                None => overlay_duration,
            });
        }
        if let Some(overlay_cost) = overlay.max_cost_usd {
            self.max_cost_usd = Some(match self.max_cost_usd {
                Some(base_cost) => base_cost.min(overlay_cost),
                None => overlay_cost,
            });
        }
        self.merge_shared_fields(&overlay);
        if let Some(other_gate) = overlay.completeness_gate {
            match &mut self.completeness_gate {
                Some(gate) => gate.merge_override(other_gate),
                None => self.completeness_gate = Some(other_gate),
            }
        }
    }

    fn merge_shared_fields(&mut self, other: &Self) {
        if other.verifier_model.is_some() {
            self.verifier_model.clone_from(&other.verifier_model);
            self.verifier_profile = None;
        }
        if other.verifier_profile.is_some() {
            self.verifier_profile.clone_from(&other.verifier_profile);
            self.verifier_model = None;
        }
        if other.verifier_reasoning_effort.is_some() {
            self.verifier_reasoning_effort = other.verifier_reasoning_effort;
        }
        if other.verifier_max_tokens.is_some() {
            self.verifier_max_tokens = other.verifier_max_tokens;
        }
        if other.verifier_timeout_ms.is_some() {
            self.verifier_timeout_ms = other.verifier_timeout_ms;
        }
        if other.verifier_prompt.is_some() {
            self.verifier_prompt.clone_from(&other.verifier_prompt);
        }
        if other.verifier_system.is_some() {
            self.verifier_system.clone_from(&other.verifier_system);
        }
        if other.cooldown_secs.is_some() {
            self.cooldown_secs = other.cooldown_secs;
        }
        if other.max_backoff_secs.is_some() {
            self.max_backoff_secs = other.max_backoff_secs;
        }
    }

    /// Returns the effective default `max_rounds` (`None` means unlimited).
    pub const fn effective_max_rounds(&self) -> Option<u32> {
        self.max_rounds
    }

    /// Returns the effective default `max_duration_secs` (`None` means unlimited).
    pub const fn effective_max_duration_secs(&self) -> Option<u64> {
        self.max_duration_secs
    }

    /// Returns the effective default `cooldown_secs`.
    pub fn effective_cooldown_secs(&self) -> u64 {
        self.cooldown_secs.unwrap_or(DEFAULT_COOLDOWN_SECS)
    }

    /// Returns the effective default `max_backoff_secs` (`0` disables backoff delay).
    pub fn effective_max_backoff_secs(&self) -> u64 {
        self.max_backoff_secs.unwrap_or(DEFAULT_MAX_BACKOFF_SECS)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use indoc::indoc;

    use super::{CompletenessGateConfig, GoalConfig};

    #[test]
    fn parses_valid_toml_and_layers_overrides() {
        let mut base = GoalConfig::from_toml_str(indoc! {r#"
            max_rounds = 20
            max_duration_secs = 7200
            max_cost_usd = 5.0
            verifier_profile = "fast"
            cooldown_secs = 10
            max_backoff_secs = 120

            [completeness_gate]
            enabled = true
            profile = "fast"
            max_stop_blocks = 2
        "#})
        .expect("parse base");

        let override_cfg = GoalConfig::from_toml_str(indoc! {r#"
            max_rounds = 40
            verifier_model = "test-model"

            [completeness_gate]
            model = "test-model-alt"
        "#})
        .expect("parse override");

        base.merge_override(override_cfg);
        base.validate().expect("merged config must remain valid");

        assert_eq!(base.effective_max_rounds(), Some(40));
        assert_eq!(base.effective_max_duration_secs(), Some(7200));
        assert_eq!(GoalConfig::default().effective_max_rounds(), None);
        assert_eq!(GoalConfig::default().effective_max_duration_secs(), None);
        assert_eq!(base.max_cost_usd, Some(5.0));
        assert_eq!(base.verifier_model.as_deref(), Some("test-model"));
        assert_eq!(base.verifier_profile, None);
        let gate = base.completeness_gate.expect("gate");
        assert!(gate.is_enabled());
        assert_eq!(gate.model.as_deref(), Some("test-model-alt"));
        assert_eq!(gate.profile, None);
        assert_eq!(gate.effective_max_stop_blocks(), 2);
    }

    #[test]
    fn merge_overlay_ignores_state_dir_and_clamps_budget_caps() {
        let mut base = GoalConfig {
            max_rounds: Some(20),
            max_duration_secs: Some(3_600),
            max_cost_usd: Some(5.0),
            state_dir: Some(PathBuf::from("/trusted/goals")),
            ..GoalConfig::default()
        };

        let weakening_overlay = GoalConfig {
            max_rounds: Some(200),
            max_duration_secs: Some(86_400),
            max_cost_usd: Some(50.0),
            state_dir: Some(PathBuf::from("/untrusted/override")),
            ..GoalConfig::default()
        };
        base.merge_overlay(weakening_overlay);

        assert_eq!(base.max_rounds, Some(20));
        assert_eq!(base.max_duration_secs, Some(3_600));
        assert_eq!(base.max_cost_usd, Some(5.0));
        assert_eq!(base.state_dir, Some(PathBuf::from("/trusted/goals")));

        let tightening_overlay = GoalConfig {
            max_rounds: Some(10),
            max_duration_secs: Some(1_800),
            max_cost_usd: Some(2.0),
            ..GoalConfig::default()
        };
        base.merge_overlay(tightening_overlay);

        assert_eq!(base.max_rounds, Some(10));
        assert_eq!(base.max_duration_secs, Some(1_800));
        assert_eq!(base.max_cost_usd, Some(2.0));

        let mut unlimited = GoalConfig::default();
        unlimited.merge_overlay(GoalConfig {
            max_rounds: Some(12),
            max_duration_secs: Some(900),
            max_cost_usd: Some(1.5),
            ..GoalConfig::default()
        });
        assert_eq!(unlimited.max_rounds, Some(12));
        assert_eq!(unlimited.max_duration_secs, Some(900));
        assert_eq!(unlimited.max_cost_usd, Some(1.5));

        unlimited.merge_overlay(GoalConfig::default());
        assert_eq!(unlimited.max_rounds, Some(12));
        assert_eq!(unlimited.max_duration_secs, Some(900));
        assert_eq!(unlimited.max_cost_usd, Some(1.5));
    }

    #[test]
    fn rejects_invalid_configurations() {
        let cases = [
            (
                "both verifier_model and verifier_profile",
                GoalConfig {
                    verifier_model: Some("test-model".to_owned()),
                    verifier_profile: Some("fast".to_owned()),
                    ..GoalConfig::default()
                },
            ),
            (
                "zero max_rounds",
                GoalConfig {
                    max_rounds: Some(0),
                    ..GoalConfig::default()
                },
            ),
            (
                "zero max_duration_secs",
                GoalConfig {
                    max_duration_secs: Some(0),
                    ..GoalConfig::default()
                },
            ),
            (
                "negative max_cost_usd",
                GoalConfig {
                    max_cost_usd: Some(-1.0),
                    ..GoalConfig::default()
                },
            ),
            (
                "NaN max_cost_usd",
                GoalConfig {
                    max_cost_usd: Some(f64::NAN),
                    ..GoalConfig::default()
                },
            ),
            (
                "gate with both model and profile",
                GoalConfig {
                    completeness_gate: Some(CompletenessGateConfig {
                        model: Some("test-model".to_owned()),
                        profile: Some("fast".to_owned()),
                        ..CompletenessGateConfig::default()
                    }),
                    ..GoalConfig::default()
                },
            ),
        ];

        for (label, cfg) in cases {
            assert!(
                cfg.validate().is_err(),
                "expected validation failure for {label}"
            );
        }
    }
}
