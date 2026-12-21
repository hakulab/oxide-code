//! Deterministic SVG preview and animated demo generator for `ox-tui`.

pub mod animated;
pub mod cursor_backend;
pub mod demo_frames;
pub mod preview_scenes;
pub mod statusline_helper;

use std::sync::LazyLock;

use ox_core::catalog::{CatalogModel, ModelCatalog};

pub const SHOWCASE_MODEL_ANTHROPIC: &str = "claude-opus-5-5";
pub const SHOWCASE_MODEL_OPENAI: &str = "gpt-6.3-astra";
pub const SHOWCASE_MODEL_GOOGLE: &str = "gemini-4-neon";

pub const SHOWCASE_MODEL_IDS: [&str; 3] = [
    SHOWCASE_MODEL_ANTHROPIC,
    SHOWCASE_MODEL_OPENAI,
    SHOWCASE_MODEL_GOOGLE,
];

static BUILTIN_CATALOG: LazyLock<ModelCatalog> = LazyLock::new(ModelCatalog::builtin);

/// Panics if `id` is not in `ox-core`'s built-in catalog.
#[must_use]
pub fn showcase_model(id: &str) -> &'static CatalogModel {
    BUILTIN_CATALOG
        .get(id)
        .unwrap_or_else(|| panic!("showcase model `{id}` must exist in ox-core's built-in catalog"))
}
