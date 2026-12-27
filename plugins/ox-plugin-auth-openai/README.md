# ox-plugin-auth-openai

`ox-plugin-auth-openai` is the official out-of-process provider authentication plugin for OpenAI ChatGPT/Codex OAuth in `oxide-code`. It implements OAuth 2.0 with PKCE loopback authorization and a headless device-code flow, persisting tokens in an owner-only (`0600`) file-locked store under `$XDG_STATE_HOME/ox/openai-auth.json` without touching `~/.codex/auth.json`.

## Building

```bash
cargo build --release -p ox-plugin-auth-openai
```

## Store Resolution

`ox-plugin-auth-openai` writes its token store atomically with `0o600` file permissions and a `0o700` parent directory. It resolves the store path in precedence order (highest to lowest):

1. `config.store_path` configured under `[[plugins]].config`
2. The `OX_OPENAI_AUTH_STORE` environment variable
3. `$XDG_STATE_HOME/ox/openai-auth.json` (falling back to `$HOME/.local/state/ox/openai-auth.json`)

## Protocol Behavior

- **`initialize`**: Parses optional plugin configuration (`issuer`, `client_id`, `backend_base_url`, `callback_host`, `callback_port`, `callback_path`, `account_id`, `store_path`) and returns a manifest advertising `name: "auth-openai"` with `capabilities.provider_auth` and `capabilities.cancellation`.
- **`auth/login`**: Runs PKCE loopback authorization (falling back to device-code flow if port `1455` is already in use under `method = "auto"`), emits `auth/challenge` (or `host/notice` when the host does not advertise `auth/challenge`), and honors `$/cancelRequest`.
- **`auth/resolve`**: Returns the current bearer token, `ChatGPT-Account-Id` and `User-Agent` headers, `base_url`, `expires_at`, and `wire_hints`, performing single-flight cross-process locked token refresh proactively or on `force_refresh: true`. Returns JSON-RPC error `-32010` when interactive login is required.
- **`auth/status`**: Reports stored authentication state, account identifier, label, and expiry.
- **`auth/logout`**: Clears stored credentials for the requested account.
- **`shutdown`**: Cancels in-flight login tasks, replies `{}`, and exits cleanly.
