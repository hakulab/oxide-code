# `ox-plugin-statusline`

Out-of-process statusline renderer for `oxide-code` (`ox-tui`). Discovered and launched directly by `ox-tui` under `[statusline]`, it renders ANSI SGR-styled status bars in `pill`, `plain`, or `powerline` layouts via a shared Unix-socket daemon, private stdio RPC, or one-shot `--once` mode.

## Building

```bash
cargo build --release -p ox-plugin-statusline
nix build '.#ox-plugin-statusline'
```

## Documentation

- [Statusline Plugin Reference](../../docs/reference/plugins/statusline.md)
- [Official Plugins](../../docs/reference/plugins/index.md)
- [Statusline Reference](../../docs/reference/tui/statusline.md)
