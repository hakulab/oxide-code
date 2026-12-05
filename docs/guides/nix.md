---
title: Nix
description: Exported Nix packages, overlay, and Home Manager module from the oxide-code flake.
---

`oxide-code` exports Nix packages, an overlay, and a Home Manager module from its flake.

## Run Directly

Run `ox` without installing it:

```bash
nix run github:hakulab/oxide-code
```

Run the MCP plugin package:

```bash
nix run github:hakulab/oxide-code#ox-plugin-mcp
```

## Overlay

Add `oxide-code` as a flake input and apply `overlays.default` to expose `pkgs.ox` and `pkgs.ox-plugin-mcp`:

```nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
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

Import `oxide-code.homeManagerModules.default` (also exported as `oxide-code.homeManagerModules.oxide-code`) in your Home Manager configuration to enable `programs.oxide-code`:

```nix
{ inputs, pkgs, ... }:
{
  imports = [ inputs.oxide-code.homeManagerModules.default ];

  programs.oxide-code = {
    enable = true;
    plugins = [
      inputs.oxide-code.packages.${pkgs.stdenv.hostPlatform.system}.ox-plugin-mcp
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
- `programs.oxide-code.package`: Package to install (defaults to `packages.<system>.ox` from this flake).
- `programs.oxide-code.plugins`: Extra plugin packages installed alongside `ox` in `home.packages`.
- `programs.oxide-code.settings`: Freeform TOML attribute set written to `$XDG_CONFIG_HOME/ox/config.toml` when non-empty. See the [Configuration](../reference/core/configuration.md) reference for the full schema.
