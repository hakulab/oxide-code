# Model Catalog and Profiles

`ox-core` loads model metadata from TOML data via `ModelCatalog::builtin`, `ModelCatalog::from_toml`, and `ModelCatalog::load_file`. The built-in catalog dogfoods the same schema and lives in [`crates/ox-core/catalog/models.toml`](../../crates/ox-core/catalog/models.toml).

## Catalog Schema

Each entry in a catalog file is a `[[models]]` table. Unknown keys are rejected.

```toml
[[models]]
id = "gemini-4-neon"
provider_wire = "google"
context_window = 1048576
max_output_tokens = 65536
supports_reasoning = true
tier = "flagship"
```

| Field                | Type    | Required | Description                                               |
| -------------------- | ------- | -------- | --------------------------------------------------------- |
| `id`                 | string  | yes      | Unique wire model identifier                              |
| `provider_wire`      | string  | yes      | Wire protocol (`google`, `openai`, or `anthropic`)        |
| `context_window`     | integer | yes      | Maximum input context window in tokens                    |
| `max_output_tokens`  | integer | yes      | Maximum output tokens per response                        |
| `supports_reasoning` | boolean | no       | Whether reasoning effort controls apply (default `false`) |
| `tier`               | string  | yes      | Profile tier (`flagship`, `standard`, or `mini`)          |

## Extending or Overriding the Built-in Catalog

Load a custom TOML file with `ModelCatalog::load_file` and call `ModelCatalog::merge` on `ModelCatalog::builtin()`. Matching `id` entries replace the built-in definitions, and new `id` entries are added.

## Tier Profiles

Models are grouped into three capability tiers:

- **`flagship`**: Highest-capability frontier models for complex tasks.
- **`standard`**: Balanced general-purpose models for everyday coding.
- **`mini`**: Fast, low-cost models for lightweight or high-volume tasks.

Override the default model selected for any tier in `config.toml` under `[profiles]`:

```toml
[profiles]
flagship = "gemini-4-neon"
standard = "claude-sonnet-5-5"
mini = "gpt-6-luna"
```

`ModelCatalog::resolve_tier(tier, &config.profiles)` looks up the configured override ID when present and otherwise returns the first catalog entry in that tier (in lexicographical ID order).
