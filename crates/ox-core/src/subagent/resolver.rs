//! Cross-provider model and profile resolution for spawned subagents.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};

use ox_sys::sync::{lock_unpoisoned, read_unpoisoned, write_unpoisoned};

use super::SpawnError;
use crate::catalog::{CatalogModel, ModelCatalog, ModelPricing};
use crate::client::{ReasoningEffort, Wire, build_wire};
use crate::config::{AgentProfile, ModelConfig, ProviderConfig};

/// Resolved streaming wire and model parameters for a spawned subagent.
#[derive(Clone)]
pub struct ResolvedModelTarget {
    /// Streaming wire client for the resolved provider.
    pub wire: Arc<dyn Wire>,
    /// Wire-level model identifier.
    pub model: String,
    /// Optional provider identifier reported in telemetry hooks.
    pub provider: Option<String>,
    /// Optional per-model token pricing rates.
    pub pricing: Option<ModelPricing>,
    /// Optional human-friendly display name from the model catalog.
    pub display_name: Option<String>,
    /// Optional model context window in tokens.
    pub context_window: Option<u64>,
    /// Optional maximum output tokens per turn.
    pub max_output_tokens: Option<u32>,
    /// Optional reasoning effort level clamped to the model catalog.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Optional catalog model metadata used to refresh attachment resolution.
    pub catalog_model: Option<CatalogModel>,
}

impl ResolvedModelTarget {
    /// Returns the non-empty human-friendly model display name, falling back to [`Self::model`].
    #[must_use]
    pub fn display_model(&self) -> &str {
        self.display_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.model)
    }
}

/// Resolves a subagent's optional `profile`, `model`, and `reasoning_effort` into a wire target.
pub trait ModelResolver: Send + Sync {
    /// Resolves the streaming wire client and model parameters for a subagent spawn.
    fn resolve(
        &self,
        profile: Option<&str>,
        model: Option<&str>,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<ResolvedModelTarget, SpawnError>;
}

struct DefaultTargetState {
    target: ResolvedModelTarget,
    model_key: Option<String>,
}

/// Configuration-backed [`ModelResolver`] supporting cross-provider profiles and wire caching.
pub struct ConfigModelResolver {
    parent_wire: Arc<dyn Wire>,
    parent_provider: Option<String>,
    default_target: RwLock<DefaultTargetState>,
    providers: BTreeMap<String, ProviderConfig>,
    models: BTreeMap<String, ModelConfig>,
    profiles: BTreeMap<String, AgentProfile>,
    catalog: ModelCatalog,
    wire_cache: Mutex<BTreeMap<String, Arc<dyn Wire>>>,
}

impl ConfigModelResolver {
    /// Creates a resolver from configuration tables and a model catalog.
    pub fn new(
        parent_wire: Arc<dyn Wire>,
        parent_provider: Option<String>,
        default_target: ResolvedModelTarget,
        providers: BTreeMap<String, ProviderConfig>,
        models: BTreeMap<String, ModelConfig>,
        profiles: BTreeMap<String, AgentProfile>,
        catalog: ModelCatalog,
    ) -> Self {
        Self {
            parent_wire,
            parent_provider,
            default_target: RwLock::new(DefaultTargetState {
                target: default_target,
                model_key: None,
            }),
            providers,
            models,
            profiles,
            catalog,
            wire_cache: Mutex::new(BTreeMap::new()),
        }
    }

    /// Associates the initial inherited default target with its `[models.<key>]` config key.
    #[must_use]
    pub fn with_default_model_key(self, model_key: Option<String>) -> Self {
        write_unpoisoned(&self.default_target).model_key = model_key;
        self
    }

    /// Updates the inherited default target used when callers omit both `profile` and `model`.
    pub fn set_default_target(&self, target: ResolvedModelTarget) {
        self.set_default_target_with_key(target, None);
    }

    /// Updates the inherited default target along with its optional `[models.<key>]` config key.
    pub fn set_default_target_with_key(
        &self,
        target: ResolvedModelTarget,
        model_key: Option<String>,
    ) {
        *write_unpoisoned(&self.default_target) = DefaultTargetState { target, model_key };
    }

    /// Returns the model catalog used for metadata lookup and reasoning effort clamping.
    #[must_use]
    pub const fn catalog(&self) -> &ModelCatalog {
        &self.catalog
    }

    /// Resolves the [`CatalogModel`] for an optional `[models.<key>]` entry, falling back to
    /// `wire_model` when `model_key` is absent or not configured.
    #[must_use]
    pub fn catalog_model_for(
        &self,
        model_key: Option<&str>,
        wire_model: &str,
    ) -> Option<&CatalogModel> {
        model_key
            .and_then(|key| self.models.get(key))
            .and_then(|cfg| self.catalog.resolve_for_config(cfg))
            .or_else(|| self.catalog.get(wire_model))
    }

    /// Returns configured `[models.<name>]` entries in deterministic alphabetical order.
    #[must_use]
    pub const fn models(&self) -> &BTreeMap<String, ModelConfig> {
        &self.models
    }

    /// Returns the configured default reasoning effort for a `[models.<target>]` entry, if any.
    #[must_use]
    pub fn configured_reasoning_effort(&self, target: &str) -> Option<ReasoningEffort> {
        self.models
            .get(target)
            .and_then(|model| model.reasoning_effort)
    }

    fn resolve_inherited_target(
        &self,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> ResolvedModelTarget {
        let (mut target, model_key) = {
            let guard = read_unpoisoned(&self.default_target);
            (guard.target.clone(), guard.model_key.clone())
        };
        let catalog_entry = self.catalog_model_for(model_key.as_deref(), &target.model);
        if target.catalog_model.is_none() {
            target.catalog_model = catalog_entry.cloned();
        }
        if let Some(requested) = reasoning_effort {
            target.reasoning_effort = catalog_entry.map_or(Some(requested), |entry| {
                entry.clamp_reasoning_effort(requested)
            });
        }
        target
    }

    fn resolve_model_or_raw(
        &self,
        target: &str,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<ResolvedModelTarget, SpawnError> {
        if let Some(model_cfg) = self.models.get(target) {
            self.resolve_model_config(target, model_cfg, reasoning_effort)
        } else {
            Ok(self.resolve_raw_model(target, reasoning_effort))
        }
    }

    fn resolve_model_config(
        &self,
        model_key: &str,
        model_cfg: &ModelConfig,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<ResolvedModelTarget, SpawnError> {
        let provider_cfg =
            self.providers
                .get(&model_cfg.provider)
                .ok_or_else(|| SpawnError::UnknownProvider {
                    model: model_key.to_owned(),
                    provider: model_cfg.provider.clone(),
                })?;

        let wire = self.resolve_provider_wire(&model_cfg.provider, provider_cfg)?;
        let catalog_entry = self.catalog.resolve_for_config(model_cfg);
        let display_name = catalog_entry.map(|entry| entry.display_name().to_owned());
        let context_window = model_cfg
            .context_window
            .map(u64::from)
            .or_else(|| catalog_entry.map(|entry| u64::from(entry.context_window)));
        let max_output_tokens = model_cfg
            .max_output_tokens
            .or_else(|| catalog_entry.map(|entry| entry.max_output_tokens));
        let pricing = model_cfg
            .pricing
            .or_else(|| catalog_entry.and_then(|entry| entry.pricing));
        let reasoning_effort = reasoning_effort
            .or(model_cfg.reasoning_effort)
            .and_then(|effort| {
                catalog_entry.map_or(Some(effort), |entry| entry.clamp_reasoning_effort(effort))
            });

        Ok(ResolvedModelTarget {
            wire,
            model: model_cfg.model.clone(),
            provider: Some(provider_cfg.wire.as_str().to_owned()),
            pricing,
            display_name,
            context_window,
            max_output_tokens,
            reasoning_effort,
            catalog_model: catalog_entry.cloned(),
        })
    }

    fn resolve_provider_wire(
        &self,
        provider_name: &str,
        provider_cfg: &ProviderConfig,
    ) -> Result<Arc<dyn Wire>, SpawnError> {
        if self.parent_provider.as_deref() == Some(provider_name) {
            return Ok(Arc::clone(&self.parent_wire));
        }

        if let Some(cached) = lock_unpoisoned(&self.wire_cache).get(provider_name) {
            return Ok(Arc::clone(cached));
        }

        let built = build_wire(provider_cfg.clone())
            .map_err(|err| SpawnError::WireError(err.to_string()))?;
        let mut cache = lock_unpoisoned(&self.wire_cache);
        let entry = cache
            .entry(provider_name.to_owned())
            .or_insert_with(|| Arc::clone(&built));
        Ok(Arc::clone(entry))
    }

    fn resolve_raw_model(
        &self,
        wire_model: &str,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> ResolvedModelTarget {
        let catalog_entry = self.catalog.get(wire_model);
        let (wire, provider) = {
            let guard = read_unpoisoned(&self.default_target);
            (
                Arc::clone(&guard.target.wire),
                guard.target.provider.clone(),
            )
        };
        ResolvedModelTarget {
            wire,
            model: wire_model.to_owned(),
            provider,
            pricing: catalog_entry.and_then(|entry| entry.pricing),
            display_name: catalog_entry.map(|entry| entry.display_name().to_owned()),
            context_window: catalog_entry.map(|entry| u64::from(entry.context_window)),
            max_output_tokens: catalog_entry.map(|entry| entry.max_output_tokens),
            reasoning_effort: self
                .catalog
                .clamp_reasoning_effort(wire_model, reasoning_effort),
            catalog_model: catalog_entry.cloned(),
        }
    }
}

impl ModelResolver for ConfigModelResolver {
    fn resolve(
        &self,
        profile: Option<&str>,
        model: Option<&str>,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<ResolvedModelTarget, SpawnError> {
        match (profile, model) {
            (None, None) => Ok(self.resolve_inherited_target(reasoning_effort)),

            (Some(profile_name), None) => {
                let agent_profile = self
                    .profiles
                    .get(profile_name)
                    .ok_or_else(|| SpawnError::UnknownProfile(profile_name.to_owned()))?;
                let effective_effort = reasoning_effort.or(agent_profile.reasoning_effort);
                match agent_profile.model.as_deref() {
                    Some(target_key) => self.resolve_model_or_raw(target_key, effective_effort),
                    None => Ok(self.resolve_inherited_target(effective_effort)),
                }
            }

            (_, Some(model_name)) => self.resolve_model_or_raw(model_name, reasoning_effort),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use indoc::indoc;

    use super::{ConfigModelResolver, ModelResolver as _, ResolvedModelTarget};
    use crate::catalog::{ModelCatalog, ModelPricing};
    use crate::client::{ReasoningEffort, Wire};
    use crate::config::{ModelConfig, ProviderWire};
    use crate::test_support::{ScriptedWire, TEST_MODEL, TEST_MODEL_ALT, test_provider_config};

    #[test]
    fn resolve_raw_model_uses_switched_default_target_wire_and_provider() {
        let initial_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let switched_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let initial_target = ResolvedModelTarget {
            wire: Arc::clone(&initial_wire),
            model: TEST_MODEL.to_owned(),
            provider: Some("openai".to_owned()),
            pricing: None,
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            catalog_model: None,
        };
        let resolver = ConfigModelResolver::new(
            initial_wire,
            Some("primary".to_owned()),
            initial_target,
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            ModelCatalog::builtin(),
        );

        let switched_target = ResolvedModelTarget {
            wire: Arc::clone(&switched_wire),
            model: TEST_MODEL_ALT.to_owned(),
            provider: Some("anthropic".to_owned()),
            pricing: None,
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            catalog_model: None,
        };
        resolver.set_default_target(switched_target);

        let raw = resolver
            .resolve(None, Some("raw-custom-model"), None)
            .expect("raw model resolution should succeed");
        assert_eq!(raw.model, "raw-custom-model");
        assert_eq!(raw.provider.as_deref(), Some("anthropic"));
        assert!(Arc::ptr_eq(&raw.wire, &switched_wire));
    }

    #[test]
    fn resolve_model_config_applies_inline_context_window_and_pricing_without_catalog_entry() {
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let pricing = ModelPricing {
            input: 0.4,
            output: 1.6,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        let default_target = ResolvedModelTarget {
            wire: Arc::clone(&wire),
            model: TEST_MODEL.to_owned(),
            provider: Some("openai".to_owned()),
            pricing: None,
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            catalog_model: None,
        };
        let providers = BTreeMap::from([(
            "primary".to_owned(),
            test_provider_config(ProviderWire::OpenAi),
        )]);
        let models = BTreeMap::from([(
            "local-custom".to_owned(),
            ModelConfig {
                provider: "primary".to_owned(),
                model: "brand-new-unknown-model".to_owned(),
                extends: None,
                context_window: Some(96_000),
                max_output_tokens: Some(4_096),
                reasoning_effort: None,
                pricing: Some(pricing),
            },
        )]);
        let resolver = ConfigModelResolver::new(
            wire,
            Some("primary".to_owned()),
            default_target,
            providers,
            models,
            BTreeMap::new(),
            ModelCatalog::default(),
        );

        let target = resolver
            .resolve(None, Some("local-custom"), None)
            .expect("unknown model with inline overrides should resolve");
        assert_eq!(target.model, "brand-new-unknown-model");
        assert_eq!(target.context_window, Some(96_000));
        assert_eq!(target.max_output_tokens, Some(4_096));
        assert_eq!(target.pricing, Some(pricing));
    }

    #[test]
    fn resolve_model_config_keeps_shared_wire_aliases_independent() {
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let catalog = ModelCatalog::from_toml(indoc! {r#"
            [[models]]
            id = "base-reasoning"
            name = "Base Reasoning"
            provider_wire = "anthropic"
            context_window = 200000
            max_output_tokens = 32768
            supports_reasoning = true
            supported_efforts = ["low", "medium"]

            [[models]]
            id = "base-plain"
            name = "Base Plain"
            provider_wire = "openai"
            context_window = 64000
            max_output_tokens = 8192
            supports_reasoning = false
        "#})
        .unwrap();
        let pricing_a = ModelPricing {
            input: 1.0,
            output: 4.0,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        let pricing_b = ModelPricing {
            input: 2.0,
            output: 8.0,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        let default_target = ResolvedModelTarget {
            wire: Arc::clone(&wire),
            model: TEST_MODEL.to_owned(),
            provider: Some("openai".to_owned()),
            pricing: None,
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            catalog_model: None,
        };
        let providers = BTreeMap::from([(
            "relay".to_owned(),
            test_provider_config(ProviderWire::OpenAi),
        )]);
        let models = BTreeMap::from([
            (
                "alias-a".to_owned(),
                ModelConfig {
                    provider: "relay".to_owned(),
                    model: "shared-wire-id".to_owned(),
                    extends: Some("base-reasoning".to_owned()),
                    context_window: Some(150_000),
                    max_output_tokens: Some(4_096),
                    reasoning_effort: Some(ReasoningEffort::High),
                    pricing: Some(pricing_a),
                },
            ),
            (
                "alias-b".to_owned(),
                ModelConfig {
                    provider: "relay".to_owned(),
                    model: "shared-wire-id".to_owned(),
                    extends: Some("base-plain".to_owned()),
                    context_window: Some(32_000),
                    max_output_tokens: Some(2_048),
                    reasoning_effort: Some(ReasoningEffort::High),
                    pricing: Some(pricing_b),
                },
            ),
        ]);
        let resolver = ConfigModelResolver::new(
            wire,
            Some("relay".to_owned()),
            default_target,
            providers,
            models,
            BTreeMap::new(),
            catalog,
        );

        let target_a = resolver.resolve(None, Some("alias-a"), None).unwrap();
        assert_eq!(target_a.display_name.as_deref(), Some("Base Reasoning"));
        assert_eq!(target_a.context_window, Some(150_000));
        assert_eq!(target_a.max_output_tokens, Some(4_096));
        assert_eq!(target_a.pricing, Some(pricing_a));
        assert_eq!(target_a.reasoning_effort, Some(ReasoningEffort::Medium));

        let target_b = resolver.resolve(None, Some("alias-b"), None).unwrap();
        assert_eq!(target_b.display_name.as_deref(), Some("Base Plain"));
        assert_eq!(target_b.context_window, Some(32_000));
        assert_eq!(target_b.max_output_tokens, Some(2_048));
        assert_eq!(target_b.pricing, Some(pricing_b));
        assert_eq!(target_b.reasoning_effort, None);
    }

    #[test]
    fn resolve_inherited_target_clamps_effort_against_extends_base() {
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let catalog = ModelCatalog::from_toml(indoc! {r#"
            [[models]]
            id = "bounded-base"
            provider_wire = "anthropic"
            context_window = 200000
            max_output_tokens = 32768
            supports_reasoning = true
            supported_efforts = ["low", "medium"]
        "#})
        .unwrap();
        let default_target = ResolvedModelTarget {
            wire: Arc::clone(&wire),
            model: "corp/custom-deployment".to_owned(),
            provider: Some("anthropic".to_owned()),
            pricing: None,
            display_name: None,
            context_window: Some(200_000),
            max_output_tokens: Some(32_768),
            reasoning_effort: Some(ReasoningEffort::Low),
            catalog_model: None,
        };
        let models = BTreeMap::from([(
            "corp".to_owned(),
            ModelConfig {
                provider: "relay".to_owned(),
                model: "corp/custom-deployment".to_owned(),
                extends: Some("bounded-base".to_owned()),
                context_window: None,
                max_output_tokens: None,
                reasoning_effort: None,
                pricing: None,
            },
        )]);
        let resolver = ConfigModelResolver::new(
            wire,
            Some("relay".to_owned()),
            default_target,
            BTreeMap::new(),
            models,
            BTreeMap::new(),
            catalog,
        )
        .with_default_model_key(Some("corp".to_owned()));

        let inherited = resolver
            .resolve(None, None, Some(ReasoningEffort::Xhigh))
            .expect("inherited target should resolve");
        assert_eq!(inherited.reasoning_effort, Some(ReasoningEffort::Medium));
    }
}
