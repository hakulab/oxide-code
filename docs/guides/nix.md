---
title: Nix
description: Exported Nix packages, overlay, and Home Manager module from the oxide-code flake.
---

`oxide-code` exports Nix packages, an overlay, and a Home Manager module from its flake.

## Run Directly

Run `ox` with all official plugins and bundled resources (`packages.<system>.default`):

```bash
nix run github:hakulab/oxide-code
```

Run only the minimal `ox` core binary (`packages.<system>.ox`):

```bash
nix run 'github:hakulab/oxide-code#ox'
```

Run an individual official plugin package:

```bash
nix run 'github:hakulab/oxide-code#ox-plugin-mcp'
```

## Packages

The flake exports core and plugin packages per system:

- `packages.<system>.default`: `ox` wrapped with all shipped official plugins on its `PATH` and the bundled resource packages (`default` and `essentials`) under `share/ox/packages/`.
- `packages.<system>.ox`: Minimal `ox` core binary without bundled plugins or resources. On Linux, it is wrapped with `bubblewrap` (`bwrap`) appended to `PATH` for OS-level sandboxing, which `default`, `overlays.default`, and `homeManagerModules.default` inherit.
- `packages.<system>.ox-resources`: [Bundled resource packages][Bundled Resource Packages] (`default` and `essentials`) installed under `share/ox/packages/`.
- `packages.<system>.<plugin>`: Individual official plugin binaries. See [Official Plugins] for package names and descriptions.

## Overlay

Add `oxide-code` as a flake input and apply `overlays.default` to expose `pkgs.ox`, `pkgs.ox-resources`, and `pkgs.<plugin>` for each shipped plugin listed in [Official Plugins]:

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

Import `oxide-code.homeManagerModules.default` (also exported as `oxide-code.homeManagerModules.oxide-code`) in your Home Manager configuration to enable `programs.oxide-code`:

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
- `programs.oxide-code.defaultPlugins.<name>`: Install the corresponding official plugin binary (defaults to `true` for every plugin listed in [Official Plugins]).
- `programs.oxide-code.defaultResources.enable`: Link the bundled `default` and `essentials` resource packages from `ox-resources` into `$XDG_DATA_HOME/ox/packages/` (defaults to `true`).
- `programs.oxide-code.resourcePackages`: Attribute set mapping package names to paths, linked into `$XDG_DATA_HOME/ox/packages/<name>` (defaults to `{ }`).
- `programs.oxide-code.plugins`: Extra plugin packages installed alongside `ox` in `home.packages`.
- `programs.oxide-code.settings`: Freeform TOML attribute set written to `$XDG_CONFIG_HOME/ox/config.toml` when non-empty. See the [Configuration] reference for the full schema.

[Bundled Resource Packages]: ../reference/extensions/packages.md#bundled-resource-packages
[Configuration]: ../reference/core/configuration.md
[Official Plugins]: ../reference/plugins/index.md
