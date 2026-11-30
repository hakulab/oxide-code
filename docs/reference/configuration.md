# Configuration Reference

oxide-code loads layered TOML configuration (`config.toml`) from user and project config directories, with environment variable overrides for credentials and runtime settings.

## Providers

Providers are configured uniformly under `[providers.<name>]`. Every provider declares its wire protocol, endpoint, and authentication mechanism without provider-specific special cases in the core.

```toml
[providers.anthropic]
wire = "anthropic"
base_url = "https://api.anthropic.com"
api_key_file = "~/.config/ox/secrets/anthropic.key"
extra_headers = { "x-custom-header" = "value" }
extra_ca_certs = "/etc/ssl/certs/corp-ca.pem"
no_proxy = false
```

| Field            | Type                                  | Description                                                                                                               |
| ---------------- | ------------------------------------- | ------------------------------------------------------------------------------------------------------------------------- |
| `wire`           | `"google" \| "openai" \| "anthropic"` | Wire protocol adapter used for requests and streaming responses.                                                          |
| `base_url`       | `string`                              | Base API URL for the provider or gateway.                                                                                 |
| `api_key`        | `string` (optional)                   | Static API key or bearer token. Prefer `api_key_file` or `auth_command` over plaintext keys.                              |
| `api_key_file`   | `string` (optional)                   | Path to a file containing the API key (whitespace-trimmed).                                                               |
| `auth_command`   | `string` (optional)                   | Command string executed to obtain a dynamic token or credential on `stdout` (for example, a cloud CLI or secret manager). |
| `extra_headers`  | `table<string, string>` (optional)    | Additional HTTP headers sent with every request.                                                                          |
| `extra_ca_certs` | `string` (optional)                   | Path to a PEM CA certificate bundle trusted by the TLS verifier.                                                          |
| `no_proxy`       | `boolean` (optional)                  | Bypass system HTTP(S) proxies when `true`.                                                                                |

## Model Catalog and Workload Tiers

Models are data-driven entries in the catalog. Each entry binds a model ID to a configured provider and declares its capabilities (context window, max output tokens, reasoning support, and pricing metadata).

```toml
[models."claude-sonnet-5-5"]
provider = "anthropic"
context_window = 200000
max_output_tokens = 64000
reasoning = true

[tiers]
default = "claude-sonnet-5-5"
flagship = "claude-opus-5-5"
standard = "claude-sonnet-5-5"
mini = "gemini-4-hydrogen"
prose = "gemini-4-neon"
```

Workload tiers decouple features and agent roles from specific model IDs:

| Tier       | Intended Workload                                                                          |
| ---------- | ------------------------------------------------------------------------------------------ |
| `default`  | Interactive sessions and general coding tasks when no explicit model is chosen.            |
| `flagship` | Complex architecture, deep debugging, and high-stakes reviews.                             |
| `standard` | Routine implementation, refactoring, and test authoring.                                   |
| `mini`     | Fast, low-cost background tasks such as session titles, classification, and quick lookups. |
| `prose`    | Documentation, commit messages, PR descriptions, and editorial writing.                    |

## Hooks

Short-lived command hooks are declared under `[[hooks]]`:

```toml
[[hooks]]
event = "pre_tool_use"              # Lifecycle event name
matcher = "bash"                    # Optional tool or target pattern
command = ["./scripts/check.sh"]
timeout_ms = 5000
```

Hooks receive event JSON on `stdin`, may emit `hookSpecificOutput` JSON on `stdout`, and signal a blocking denial with exit code `2`.

## Plugins

Long-lived stdio JSON-RPC plugins are declared under `[plugins.<name>]`:

```toml
[plugins.mcp]
command = ["ox-plugin-mcp"]
args = ["--config", "~/.config/ox/mcp.toml"]
env = { RUST_LOG = "warn" }
enabled = true
```

## Skills

Skills are declarative instruction bundles (`SKILL.md` plus optional scripts or references) discovered from configured search paths:

```toml
[skills]
paths = ["~/.config/ox/skills", ".ox/skills"]
```

## Roles

Roles define reusable agent profiles (for example, subagent or task-specific personas) referencing a workload tier, system instructions, and tool or permission constraints:

```toml
[roles.reviewer]
tier = "flagship"
instructions = "Focus on correctness, simplicity, and boundary violations."
allowed_tools = ["read", "glob", "grep"]
```
