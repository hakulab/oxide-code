# `ox-plugin-statusline`

Out-of-process statusline renderer for `oxide-code` (`ox-tui`). Discovered and launched directly by `ox-tui` under `[statusline]`, it renders ANSI SGR-styled status bars in `pill`, `plain`, or `powerline` layouts via a shared Unix-socket daemon, private stdio RPC, or one-shot `--once` mode.

![Comparison of pill, plain, and powerline statusline styles](../../docs/assets/tui/statusline-styles.webp)

## Building

```bash
cargo build --release -p ox-plugin-statusline
nix build '.#ox-plugin-statusline'
```

## Documentation

- [Statusline Reference](../../docs/reference/tui/statusline.md)
- [Official Plugins](../../docs/reference/extensions/official-plugins.md)
