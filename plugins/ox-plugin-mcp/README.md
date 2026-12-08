# `ox-plugin-mcp`

Out-of-process Model Context Protocol (MCP) bridge plugin for `oxide-code` (`ox`). It connects to local stdio and remote Streamable HTTP MCP servers and exposes their tools, prompts, and deferred tool indexes over stdio NDJSON-RPC 2.0, with an optional local Unix domain socket for `ox mcp`. `ox` auto-enables it under `name = "mcp"` when installed and configured.

## Building

```bash
cargo build --release -p ox-plugin-mcp
nix build .#ox-plugin-mcp
```

## Documentation

- [MCP Plugin Reference](../../docs/reference/extensions/mcp-plugin.md)
- [Official Plugins](../../docs/reference/extensions/official-plugins.md#ox-plugin-mcp)
- [`ox mcp` CLI Reference](../../docs/reference/core/cli.md#ox-mcp)
