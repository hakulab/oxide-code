# `ox-plugin-mcp`

Out-of-process Model Context Protocol (MCP) bridge plugin for `oxide-code` (`ox`). It connects to local stdio and remote Streamable HTTP MCP servers and exposes their tools, prompts, and deferred tool indexes over stdio NDJSON-RPC 2.0, with an optional local Unix domain socket for `ox mcp`. `ox` auto-enables it under `name = "mcp"` when installed and configured.

## Building

```bash
cargo build --release -p ox-plugin-mcp
nix build '.#ox-plugin-mcp'
```

## Documentation

- [MCP Plugin Reference](../../docs/reference/plugins/mcp.md)
- [Official Plugins](../../docs/reference/plugins/index.md)
- [Plugin Protocol](../../docs/reference/extensions/plugin-protocol.md)
