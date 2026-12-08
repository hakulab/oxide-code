# `ox-plugin-stats`

Out-of-process `/stats` plugin for `oxide-code` (`ox`). It provides the `/stats` slash command over stdio NDJSON-RPC 2.0 by querying the host SQLite state database in read-only mode, and it advertises a static `stats_command` contextual TUI hint. `ox` auto-enables it under `name = "stats"` whenever the binary is available beside `ox` or on `PATH`.

## Building

```bash
cargo build --release -p ox-plugin-stats
nix build .#ox-plugin-stats
```

## Documentation

- [Official Plugins](../../docs/reference/extensions/official-plugins.md#ox-plugin-stats)
- [Plugin Protocol](../../docs/reference/extensions/plugin-protocol.md)
