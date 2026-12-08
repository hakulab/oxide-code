# `ox-plugin-compaction`

Out-of-process conversation compaction plugin for `oxide-code` (`ox`). It handles automatic and manual (`/compact`) summarization over stdio NDJSON-RPC 2.0 by delegating summarization to `host/complete` and returning a wrapped `<compaction-summary>` payload. `ox` auto-enables it under `name = "compaction"` whenever the binary is available beside `ox` or on `PATH`.

## Building

```bash
cargo build --release -p ox-plugin-compaction
nix build .#ox-plugin-compaction
```

## Documentation

- [Compaction Reference](../../docs/reference/core/compaction.md)
- [Official Plugins](../../docs/reference/extensions/official-plugins.md#ox-plugin-compaction)
- [Plugin Protocol](../../docs/reference/extensions/plugin-protocol.md)
