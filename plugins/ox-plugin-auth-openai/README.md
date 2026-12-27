# ox-plugin-auth-openai

`ox-plugin-auth-openai` is the official out-of-process provider authentication plugin for OpenAI ChatGPT / Codex OAuth in `oxide-code`. It implements OAuth 2.0 with PKCE loopback authorization and a headless device-code flow, persisting tokens in an owner-only (`0600`) file-locked store under `$XDG_STATE_HOME/ox/openai-auth.json` without touching `~/.codex/auth.json`.

## Building

```bash
cargo build --release -p ox-plugin-auth-openai
nix build '.#ox-plugin-auth-openai'
```

## Configuration

`ox` auto-enables `ox-plugin-auth-openai` under `name = "auth-openai"` whenever a provider references it via `auth_plugin = "auth-openai"` (see [Official Plugins]). Configure a provider in `config.toml` and authenticate with `ox auth login` or TUI `/login`:

```toml title="config.toml"
[providers.openai-sub]
wire = "openai"
auth_plugin = "auth-openai"

[models.gpt]
provider = "openai-sub"
model = "gpt-6.3-astra"
```

```bash
# Browser PKCE login (or headless device-code flow with --device)
ox auth login openai-sub
ox auth login openai-sub --device

# Inspect status or clear stored credentials (see `ox auth`)
ox auth status openai-sub
ox auth logout openai-sub

# Or authenticate inside the interactive TUI:
# /login openai-sub
```

See [`ox auth`][cli-auth] for CLI authentication options.

To override defaults, add an explicit `[[plugins]]` entry with a `config` table (all fields are optional, and unknown keys are rejected):

```toml title="config.toml"
[[plugins]]
name = "auth-openai"
config = { callback_port = 0, store_path = "/path/to/openai-auth.json" }
```

| Field              | Type      | Default                                   | Description                                                                         |
| ------------------ | --------- | ----------------------------------------- | ----------------------------------------------------------------------------------- |
| `issuer`           | `string`  | `"https://auth.openai.com"`               | OAuth issuer base URL (`https://`, or `http://` for loopback hosts)                 |
| `client_id`        | `string`  | Built-in ([`config.rs`][config-rs])       | Non-empty OAuth public client identifier                                            |
| `backend_base_url` | `string`  | `"https://chatgpt.com/backend-api/codex"` | Backend API base URL returned by `auth/resolve` (`https://`, or loopback `http://`) |
| `callback_host`    | `string`  | `"127.0.0.1"`                             | Loopback host for the OAuth callback listener (`127.0.0.1`, `::1`, or `localhost`)  |
| `callback_port`    | `integer` | `1455`                                    | Loopback port for the OAuth callback listener (`0` selects an ephemeral port)       |
| `callback_path`    | `string`  | `"/auth/callback"`                        | Callback HTTP path (must begin with `/`)                                            |
| `account_id`       | `string`  | None                                      | Optional explicit ChatGPT account identifier override                               |
| `store_path`       | `path`    | None                                      | Optional explicit token store file path override                                    |

## Store Resolution

`ox-plugin-auth-openai` writes its token store atomically with `0600` file permissions and a `0700` parent directory. It resolves the store path in precedence order (highest to lowest):

1. `config.store_path` configured under `[[plugins]].config`
2. The `OX_OPENAI_AUTH_STORE` environment variable
3. `$XDG_STATE_HOME/ox/openai-auth.json` (falling back to `$HOME/.local/state/ox/openai-auth.json`)

## Protocol Behavior

- **`initialize`**: Parses optional plugin configuration and returns a manifest advertising `name: "auth-openai"` with `capabilities.provider_auth` and `capabilities.cancellation`.
- **`auth/login`**: Runs PKCE loopback authorization (under `method = "auto"`, selects device-code flow on SSH or headless Linux sessions and falls back to device-code flow if port `1455` is already in use or browser launch fails), emits `auth/challenge` (or `host/notice` when the host does not advertise `auth/challenge`), and honors `$/cancelRequest`.
- **`auth/resolve`**: Returns the current bearer token, the Codex backend headers, `base_url`, `expires_at`, and `wire_hints`, performing single-flight cross-process locked token refresh proactively or on `force_refresh: true`. Returns JSON-RPC error `-32010` when interactive login is required.
- **`auth/status`**: Reports stored authentication state, account identifier, label, and expiry.
- **`auth/logout`**: Clears stored credentials for the requested account.
- **`shutdown`**: Cancels in-flight login tasks, replies `{}`, and exits cleanly.

[cli-auth]: ../../docs/reference/core/cli.md#ox-auth
[config-rs]: src/config.rs
[Official Plugins]: ../../docs/reference/plugins/index.md
