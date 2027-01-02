---
title: Model Catalog and Profiles
description: Built-in and custom TOML model catalogs, capabilities, and provider profiles.
sidebar:
  order: 3
---

`ox` loads objective model metadata from TOML catalog files. The built-in catalog uses the same schema and lives in [`crates/ox-core/catalog/models.toml`][models-catalog].

## Catalog Schema

Each entry in a catalog file is a `[[models]]` table storing objective model capabilities. Unknown keys are rejected.

```toml title="models.toml"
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

## Catalog Layers and Precedence

`ox` merges catalog layers in ascending precedence so later layers patch or replace matching `id` entries and add new `id` entries:

| Layer        | Path                                     | Description                                                               |
| ------------ | ---------------------------------------- | ------------------------------------------------------------------------- |
| Built-in     | Bundled `catalog/models.toml`            | Offline seed loaded first for all workspaces                              |
| Synced cache | `$XDG_CACHE_HOME/ox/catalog/models.toml` | Populated by [`ox-plugin-catalog`][Catalog Plugin] via `/models sync`     |
| User         | `$XDG_CONFIG_HOME/ox/models.toml`        | User overrides                                                            |
| Project      | `.ox/models.toml`                        | Trusted project overrides in the working directory, taking top precedence |

Catalog lookups check exact IDs first. When no exact match exists and the identifier contains `/`, `ox` strips leading `segment/` prefixes left-to-right and returns the longest matching suffix, so gateway-prefixed identifiers inherit catalog capabilities automatically.

Override entries can omit unchanged fields when `id` matches an existing entry (exact or slash-suffix) or when `extends` references an existing base model:

```toml title="models.toml"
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

Missing layer files are skipped. When an `extends` reference fails and the synced cache file is missing, `ox` suggests running `/models sync`. Project-local `.ox/` overrides require workspace trust (`--trust` or `trusted.toml`, see [Project Trust]).

## Dynamic Catalog Sync and Live Reload

The official [`ox-plugin-catalog`][Catalog Plugin] plugin keeps `$XDG_CACHE_HOME/ox/catalog/models.toml` current without adding network code to `ox-core`. It is auto-enabled as `name = "catalog"` whenever `ox-plugin-catalog` is available beside `ox` or on `PATH`.

| Command                  | Description                                                                  |
| ------------------------ | ---------------------------------------------------------------------------- |
| `/models`                | List models from synced cache, user, and trusted project catalogs            |
| `/models list [filter]`  | Filter models case-insensitively by ID, display name, or wire (max 50 rows)  |
| `/models sync [--force]` | Sync catalog from configured sources (`--force` bypasses TTL and ETag cache) |
| `/models info <id>`      | Show full metadata and pricing for a model (exact or slash-suffix match)     |

Configure `ox-plugin-catalog` under `[[plugins]]` in `config.toml`:

```toml title="config.toml"
[[plugins]]
name = "catalog"

[plugins.config]
auto_sync = true
ttl_hours = 24
request_timeout_ms = 15000

[plugins.config.sources.models_dev]
enabled = true
url = "https://models.dev/api.json"

[[plugins.config.sources.providers]]
name = "local-openai"
wire = "openai"
base_url = "http://127.0.0.1:8000/v1"
```

- On `SessionStart`, when `auto_sync` is `true` and the cache is older than `ttl_hours`, the plugin refreshes the cache in the background without blocking startup.
- Active TUI and ACP sessions watch catalog file metadata and live-reload updated catalog entries after plugin commands, before turns, when opening model or effort pickers, and when resolving subagents, refreshing pricing, context window, output limits, reasoning effort clamping, and attachment capabilities in place.

## Optional Custom Pricing

The bundled seed catalog omits vendor pricing because rates change independently of releases. Running `/models sync` populates current USD-per-million-token pricing from `models.dev` into the synced cache layer. To override or add rates locally, define a `[models.pricing]` table (or inline `pricing = { ... }`) in `$XDG_CONFIG_HOME/ox/models.toml` or `.ox/models.toml`, or set `pricing` directly on `[models.<name>]` in `config.toml`:

```toml title="models.toml"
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
- When pricing is configured for the active model, `ox` estimates per-turn costs for [`/stats`][Stats Plugin] and accumulates `cost_usd` in the [statusline][Statusline] payload.
- `reasoning_tokens` is excluded from the sum because providers already count reasoning tokens inside `output_tokens`.

## Reasoning Effort Clamping

Use `off`, `low`, `medium`, `high`, `xhigh`, or `max` to request a reasoning effort. The [built-in catalog][models-catalog] lists the supported levels for each model.

- If `supports_reasoning` is `false`, `reasoning_effort` is omitted from provider requests.
- If `supported_efforts` is non-empty and the requested level is unsupported, it clamps downward to the highest supported level not exceeding the request. When every supported level exceeds the request, it clamps to the lowest supported level.
- If `supported_efforts` is empty or the model `id` is not in the catalog, `reasoning_effort` passes through unchanged.

## User-Defined Profiles

The built-in catalog does not assign tier preferences. Define named profiles in `config.toml` under `[profiles]`:

```toml title="config.toml"
default_model = "gemini-4-neon"

[profiles]
flagship = "gemini-4-carbon"
standard = "gemini-4-neon"
mini = "gemini-helium"
```

CLI `--profile <name>` and [`invoke_subagent`][Subagents] look up profiles by key and fail strictly when a requested profile is missing. See [Configuration][profiles-config] for the canonical profile field table and standalone `profiles/` file schema.

[Catalog Plugin]: ../../../plugins/ox-plugin-catalog/README.md
[models-catalog]: ../../../crates/ox-core/catalog/models.toml
[profiles-config]: configuration.md#profiles
[Project Trust]: trust.md
[Stats Plugin]: ../../../plugins/ox-plugin-stats/README.md
[Statusline]: ../tui/statusline.md
[Subagents]: ../extensions/subagents.md
