# Model Catalog and Profiles

`ox-core` loads objective model metadata from TOML data via `ModelCatalog::builtin`, `ModelCatalog::from_toml`, and `ModelCatalog::load_file`. The built-in catalog dogfoods the same schema and lives in [`crates/ox-core/catalog/models.toml`](../../crates/ox-core/catalog/models.toml).

## Catalog Schema

Each entry in a catalog file is a `[[models]]` table storing objective model capabilities. Unknown keys are rejected.

```toml
[[models]]
id = "gemini-4-carbon"
provider_wire = "google"
context_window = 1048576
max_output_tokens = 65536
supports_reasoning = true
```

| Field                | Type    | Required | Description                                               |
| -------------------- | ------- | -------- | --------------------------------------------------------- |
| `id`                 | string  | yes      | Unique wire model identifier                              |
| `provider_wire`      | string  | yes      | Wire protocol (`google`, `openai`, or `anthropic`)        |
| `context_window`     | integer | yes      | Maximum input context window in tokens                    |
| `max_output_tokens`  | integer | yes      | Maximum output tokens per response                        |
| `supports_reasoning` | boolean | no       | Whether reasoning effort controls apply (default `false`) |

## Extending or Overriding the Built-in Catalog

Load a custom TOML file with `ModelCatalog::load_file` and call `ModelCatalog::merge` on `ModelCatalog::builtin()`. Matching `id` entries replace the built-in definitions, and new `id` entries are added.

## User-Defined Profiles

The built-in catalog does not assign tier preferences. Define named profiles such as `flagship`, `standard`, `mini`, or any custom name in `config.toml` under `[profiles]`:

```toml
default_model = "gemini-4-neon"

[profiles]
flagship = "gemini-4-carbon"
standard = "gemini-4-neon"
mini = "gemini-4-hydrogen"
```

`Config::resolve_profile(name)` returns the model alias or ID configured for `name`, falling back to `default_model` when that profile is not defined.
