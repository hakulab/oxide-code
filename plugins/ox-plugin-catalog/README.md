# ox-plugin-catalog

`ox-plugin-catalog` is the official dynamic model catalog sync and discovery plugin for `oxide-code`. It fetches objective model metadata from `models.dev` and optional configured provider `/v1/models` endpoints, normalizes entries into `ox`'s TOML catalog schema, and writes them atomically to `$XDG_CACHE_HOME/ox/catalog/models.toml`.

## Building

```bash
cargo build --release -p ox-plugin-catalog
nix build '.#ox-plugin-catalog'
```

## Usage

Run `/models` interactively to browse, inspect, and sync the model catalog:

| Command                  | Description                                                                  |
| ------------------------ | ---------------------------------------------------------------------------- |
| `/models`                | List models from synced cache, user, and trusted project catalogs            |
| `/models list [filter]`  | Filter models case-insensitively by ID, display name, or wire (max 50 rows)  |
| `/models sync [--force]` | Sync catalog from configured sources (`--force` bypasses TTL and ETag cache) |
| `/models info <id>`      | Show full metadata and pricing for a model (exact or slash-suffix match)     |

## Configuration

`ox` auto-enables `ox-plugin-catalog` under `name = "catalog"` whenever the binary is available beside `ox` or on `PATH`. Customize sync behavior under `[[plugins]].config`:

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

| Field                        | Type      | Default                       | Description                                                                                                           |
| ---------------------------- | --------- | ----------------------------- | --------------------------------------------------------------------------------------------------------------------- |
| `auto_sync`                  | `boolean` | `true`                        | Refresh stale cache in the background on `SessionStart`                                                               |
| `ttl_hours`                  | `integer` | `24`                          | Hours before the cached catalog is considered stale                                                                   |
| `cache_dir`                  | `string`  | `$XDG_CACHE_HOME/ox/catalog`  | Directory storing `models.toml` and `meta.json`                                                                       |
| `request_timeout_ms`         | `integer` | `15000`                       | Per-request HTTP timeout in milliseconds                                                                              |
| `sources.models_dev.enabled` | `boolean` | `true`                        | Enable syncing from `models.dev`                                                                                      |
| `sources.models_dev.url`     | `string`  | `https://models.dev/api.json` | Endpoint URL for `models.dev` JSON metadata                                                                           |
| `sources.providers`          | `table[]` | `[]`                          | Optional provider `/v1/models` endpoints (`name`, `wire`, `base_url`, `api_key_env`, `api_key_file`, `extra_headers`) |

## Cache Layout

All cache files live under `$XDG_CACHE_HOME/ox/catalog/` (or `cache_dir` when configured):

- `models.toml`: Deterministic sorted catalog file read directly by `ox-core` as the synced cache layer.
- `meta.json`: Schema-v1 metadata recording `last_synced_at`, `etag`, `models_dev_url`, `model_count`, and `sources`.
- `models.toml.lock`: Private (`0o600`) advisory lock serializing concurrent writers before atomic rename.

## Offline and Privacy Notes

- Setting `auto_sync = false` disables background network requests on session startup.
- Provider `/v1/models` discovery is opt-in and only queries endpoints explicitly listed under `sources.providers`.
- `ox` always loads its bundled offline seed catalog first, so offline sessions continue working without a synced cache.
