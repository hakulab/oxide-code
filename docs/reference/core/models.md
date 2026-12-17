---
title: Model Catalog and Profiles
description: Built-in and custom TOML model catalogs, capabilities, and provider profiles.
sidebar:
  order: 3
---

`ox-core` loads objective model metadata from TOML data via `ModelCatalog::builtin`, `ModelCatalog::load_from`, and `ModelCatalog::from_toml`. The built-in catalog dogfoods the same schema and lives in [`crates/ox-core/catalog/models.toml`][models-catalog].

## Catalog Schema

Each entry in a catalog file is a `[[models]]` table storing objective model capabilities. Unknown keys are rejected.

```toml
[[models]]
id = "my-local-model"
name = "My Local Model"
provider_wire = "openai"
context_window = 131072
max_output_tokens = 16384
supports_reasoning = true
supported_efforts = ["low", "medium", "high"]
input_modalities = ["text", "image"]
```

| Field                  | Type       | Default    | Description                                                          |
| ---------------------- | ---------- | ---------- | -------------------------------------------------------------------- |
| `id`                   | `string`   | Required   | Unique wire model identifier                                         |
| `extends`              | `string`   | None       | Optional base catalog model ID to inherit unspecified fields from    |
| `name`                 | `string`   | None       | Optional human-friendly display name for the TUI                     |
| `provider_wire`        | `string`   | Required\* | Wire protocol (`google`, `openai`, or `anthropic`)                   |
| `context_window`       | `integer`  | Required\* | Maximum input context window in tokens                               |
| `max_output_tokens`    | `integer`  | Required\* | Maximum output tokens per response                                   |
| `supports_reasoning`   | `boolean`  | `false`    | Whether reasoning effort controls apply                              |
| `supported_efforts`    | `string[]` | `[]`       | Optional list of accepted `reasoning_effort` levels                  |
| `input_modalities`     | `string[]` | `["text"]` | Accepted input modalities (`text`, `image`, `pdf`, `audio`, `video`) |
| `max_attachment_bytes` | `integer`  | None       | Optional maximum attachment payload size in bytes                    |
| `pricing`              | `table`    | None       | Optional per-model token pricing rates in USD per million tokens     |

\* Required only for standalone entries that neither match an existing model nor declare `extends`.

## Local Catalog Overrides

`ModelCatalog::load_from` merges these layers in ascending precedence (later layers patch or replace matching `id` entries and add new `id` entries):

| Layer    | Path                              | Description                                                       |
| -------- | --------------------------------- | ----------------------------------------------------------------- |
| Built-in | Bundled `catalog/models.toml`     | Loaded first for all workspaces                                   |
| User     | `$XDG_CONFIG_HOME/ox/models.toml` | User overrides                                                    |
| Project  | `.ox/models.toml`                 | Project overrides in the working directory, taking top precedence |

Catalog lookups check exact IDs first. When no exact match exists and the identifier contains `/`, `ModelCatalog::get` strips leading `segment/` prefixes left-to-right and returns the longest matching suffix, so gateway-prefixed identifiers inherit built-in capabilities automatically.

Override entries can omit unchanged fields when `id` matches an existing entry (exact or slash-suffix) or when `extends` references an existing base model:

```toml
# Patch pricing on a built-in model without repeating its capabilities
[[models]]
id = "gemini-4-neon"
pricing = { input = 1.25, output = 5.0 }

# Derive a custom deployment ID from a built-in model
[[models]]
id = "corp/custom-deployment"
extends = "gemini-4-neon"
context_window = 500000
```

Missing override files are skipped. Project-local `.ox/` overrides require workspace trust (`--trust` or `trusted.toml`, see [Project Trust]). You can also parse a standalone TOML snippet with `ModelCatalog::from_toml` and merge it into `ModelCatalog::builtin()` via `ModelCatalog::merge`.

## Optional Custom Pricing

The bundled catalog intentionally omits vendor pricing because rates change independently of releases. Define a `[models.pricing]` table (or inline `pricing = { ... }`) in `$XDG_CONFIG_HOME/ox/models.toml` or `.ox/models.toml`, or set `pricing` directly on `[models.<name>]` in `config.toml`, to enable local cost estimation:

```toml
[[models]]
id = "my-local-model"
provider_wire = "openai"
context_window = 131072
max_output_tokens = 16384

[models.pricing]
input = 3.0
output = 15.0
cache_read = 0.3
cache_write = 3.75
```

| Field         | Type    | Default  | Description                              |
| ------------- | ------- | -------- | ---------------------------------------- |
| `input`       | `float` | Required | USD per million input tokens             |
| `output`      | `float` | Required | USD per million output tokens            |
| `cache_read`  | `float` | `0.0`    | USD per million cache-read input tokens  |
| `cache_write` | `float` | `0.0`    | USD per million cache-write input tokens |

- Every rate must be a finite non-negative number, and unknown keys are rejected.
- When pricing is configured for the active model, `ox` estimates per-turn `cost_micros` (1 USD = 1,000,000 micros) in `usage_events` for `/stats` and accumulates `cost_usd` in `StatusLineInput`.
- `reasoning_tokens` is excluded from the sum because providers already count reasoning tokens inside `output_tokens`.

## Reasoning Effort Clamping

Use `off`, `low`, `medium`, `high`, `xhigh`, or `max` to request a reasoning effort. The [built-in catalog][models-catalog] lists the supported levels for each model.

- If `supports_reasoning` is `false`, `reasoning_effort` is omitted (`None`).
- If `supported_efforts` is non-empty and the requested level is unsupported, it clamps downward to the highest supported level not exceeding the request. When every supported level exceeds the request, it clamps to the lowest supported level.
- If `supported_efforts` is empty or the model `id` is not in the catalog, `reasoning_effort` passes through unchanged.

## User-Defined Profiles

The built-in catalog does not assign tier preferences. Define named profiles in `config.toml` under `[profiles]`:

```toml
default_model = "gemini-4-neon"

[profiles]
flagship = "gemini-4-carbon"
standard = "gemini-4-neon"
mini = "gemini-4-hydrogen"
```

`Config::profile(name)` looks up a named `AgentProfile` by key, and CLI `--profile <name>` and `invoke_subagent` fail strictly when a requested profile is missing. See [Configuration][profiles-config] for the canonical `AgentProfile` field table and standalone `profiles/` file schema.

[models-catalog]: ../../../crates/ox-core/catalog/models.toml
[profiles-config]: configuration.md#profiles
[Project Trust]: trust.md
