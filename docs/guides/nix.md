---
title: Nix
description: Exported Nix packages, overlay, and Home Manager module from the oxide-code flake.
---

`oxide-code` exports Nix packages, an overlay, and a Home Manager module from its flake.

## Run Directly

Run `ox` with all official plugins bundled (`packages.<system>.default`):

```bash
nix run github:hakulab/oxide-code
```

Run only the minimal `ox` core binary (`packages.<system>.ox`):

```bash
nix run github:hakulab/oxide-code#ox
```

Run an individual official plugin package:

```bash
nix run github:hakulab/oxide-code#ox-plugin-mcp
```

## Packages

The flake exports six packages per system:

- `packages.<system>.default`: `ox` wrapped with `ox-plugin-compaction`, `ox-plugin-mcp`, `ox-plugin-stats`, and `ox-plugin-statusline` on its `PATH`.
- `packages.<system>.ox`: Minimal `ox` core binary without bundled plugins.
- `packages.<system>.ox-plugin-compaction`: Conversation compaction plugin.
- `packages.<system>.ox-plugin-mcp`: MCP bridge plugin.
- `packages.<system>.ox-plugin-stats`: Usage statistics (`/stats`) plugin.
- `packages.<system>.ox-plugin-statusline`: Bundled statusline renderer plugin.

## Overlay

Add `oxide-code` as a flake input and apply `overlays.default` to expose `pkgs.ox`, `pkgs.ox-plugin-compaction`, `pkgs.ox-plugin-mcp`, `pkgs.ox-plugin-stats`, and `pkgs.ox-plugin-statusline`:

```nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";
    oxide-code.url = "github:hakulab/oxide-code";
  };

  outputs = { nixpkgs, oxide-code, ... }: {
    pkgs = import nixpkgs {
      system = "x86_64-linux";
      overlays = [ oxide-code.overlays.default ];
    };
  };
}
```

## Home Manager

Import `oxide-code.homeManagerModules.default` (also exported as `oxide-code.homeManagerModules.oxide-code`) in your Home Manager configuration to enable `programs.oxide-code`. Official plugins (`compaction`, `mcp`, `stats`, and `statusline`) are installed by default and can be disabled individually:

```nix
{ inputs, ... }:
{
  imports = [ inputs.oxide-code.homeManagerModules.default ];

  programs.oxide-code = {
    enable = true;
    defaultPlugins.stats = false;
    plugins = [
      # Extra third-party or custom plugin packages
    ];
    settings = {
      default_model = "gemini-4-neon";
      providers.google.wire = "google";
      models.gemini-4-neon = {
        provider = "google";
        model = "gemini-4-neon";
      };
    };
  };
}
```

### Options

- `programs.oxide-code.enable`: Install `ox` and manage its configuration.
- `programs.oxide-code.package`: Core package to install (defaults to `packages.<system>.ox` from this flake).
- `programs.oxide-code.defaultPlugins.compaction`: Install `ox-plugin-compaction` (defaults to `true`).
- `programs.oxide-code.defaultPlugins.mcp`: Install `ox-plugin-mcp` (defaults to `true`).
- `programs.oxide-code.defaultPlugins.stats`: Install `ox-plugin-stats` (defaults to `true`).
- `programs.oxide-code.defaultPlugins.statusline`: Install `ox-plugin-statusline` (defaults to `true`).
- `programs.oxide-code.plugins`: Extra plugin packages installed alongside `ox` in `home.packages`.
- `programs.oxide-code.settings`: Freeform TOML attribute set written to `$XDG_CONFIG_HOME/ox/config.toml` when non-empty. See the [Configuration](../reference/core/configuration.md) reference for the full schema.
