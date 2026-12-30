---
title: Nix
description: Exported Nix packages, wrapper library, overlay, and Home Manager module from the oxide-code flake.
---

`oxide-code` exports Nix packages, a wrapper helper (`lib.mkOx`), an overlay, and a Home Manager module from its flake.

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

- `packages.<system>.default`: Wrapped `ox` binary assembled via `lib.mkOx`. Its `bin/` directory exposes only `ox`, with all shipped official plugins prefixed to its `PATH` and the [bundled resource packages][Bundled Resource Packages] prefixed to its `XDG_DATA_DIRS`.
- `packages.<system>.ox`: Minimal `ox` core binary without bundled plugins or resources. On Linux, it is wrapped with `bubblewrap` (`bwrap`) appended to `PATH` for OS-level sandboxing, which `default`, `overlays.default`, and `homeManagerModules.default` inherit, and which `lib.mkOx` preserves when wrapping `packages.<system>.ox`.
- `packages.<system>.ox-resources`: [Bundled resource packages][Bundled Resource Packages] installed under `share/ox/packages/`.
- `packages.<system>.<plugin>`: Individual official plugin binaries. See [Official Plugins] for package names and descriptions.

## Custom Assemblies (`lib.mkOx`)

Use `oxide-code.lib.mkOx` to wrap an `ox` binary with a custom set of plugins, resource packages, or `makeWrapper` flags. When `plugins`, `resourcePackages`, and `extraWrapperArgs` are all empty, `lib.mkOx` returns `ox` unchanged.

```nix
oxide-code.lib.mkOx {
  inherit pkgs;
  ox = oxide-code.packages.${system}.ox;
  plugins = [
    oxide-code.packages.${system}.ox-plugin-tools
    oxide-code.packages.${system}.ox-plugin-mcp
  ];
  resourcePackages = {
    default = "${oxide-code.packages.${system}.ox-resources}/share/ox/packages/default";
    hakula-languages = "${inputs.plugins}/plugins/hakula-languages";
  };
  extraWrapperArgs = [
    "--set"
    "OX_LOG"
    "info"
  ];
}
```

### Arguments

- `pkgs`: Nixpkgs package set providing `lib`, `runCommand`, `makeBinaryWrapper`, and `makeWrapper`.
- `ox`: Core `ox` package providing `bin/ox`.
- `plugins`: List of plugin packages prefixed to `ox`'s `PATH` (defaults to `[ ]`).
- `resourcePackages`: Attribute set mapping package names to directories containing `package.toml`, linked under `share/ox/packages/<name>` and prefixed to `ox`'s `XDG_DATA_DIRS` (defaults to `{ }`).
- `extraWrapperArgs`: List of extra arguments passed to `makeWrapper` (defaults to `[ ]`). When empty, `lib.mkOx` uses `makeBinaryWrapper` for zero shell startup overhead.
- `name`: Derivation name (defaults to `"ox-${ox.version or "wrapped"}"`).
- `description`: Package `meta.description` (defaults to `ox.meta.description or "oxide-code"`).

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

Import `oxide-code.homeManagerModules.default` (also exported as `oxide-code.homeManagerModules.oxide-code`) in your Home Manager configuration to enable `programs.oxide-code`. The module builds a single wrapped `ox` package (`programs.oxide-code.finalPackage`) via `lib.mkOx` and adds only that package to `home.packages`, keeping plugins scoped to `ox`'s `PATH` and resource packages scoped to `ox`'s `XDG_DATA_DIRS`.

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
- `programs.oxide-code.package`: Core `ox` package to wrap and install (defaults to `packages.<system>.ox` from this flake).
- `programs.oxide-code.defaultPlugins.<name>`: Bundle the corresponding official plugin binary on `ox`'s `PATH` (defaults to `true` for every plugin listed in [Official Plugins]).
- `programs.oxide-code.plugins`: Extra plugin packages added to `ox`'s `PATH` (defaults to `[ ]`).
- `programs.oxide-code.defaultResources.enable`: Bundle the [bundled resource packages][Bundled Resource Packages] from `ox-resources` on `ox`'s `XDG_DATA_DIRS` (defaults to `true`).
- `programs.oxide-code.resourcePackages`: Attribute set mapping package names to paths containing `package.toml`, bundled on `ox`'s `XDG_DATA_DIRS` under `share/ox/packages/<name>` (defaults to `{ }`).
- `programs.oxide-code.extraWrapperArgs`: Extra arguments passed to `makeWrapper` when wrapping `ox` (defaults to `[ ]`).
- `programs.oxide-code.finalPackage`: Read-only final wrapped `ox` package assembled from `package`, enabled plugins, resource packages, and `extraWrapperArgs`.
- `programs.oxide-code.settings`: Freeform TOML attribute set written to `$XDG_CONFIG_HOME/ox/config.toml` when non-empty. See the [Configuration] reference for the full schema.

[Bundled Resource Packages]: ../reference/extensions/packages.md#bundled-resource-packages
[Configuration]: ../reference/core/configuration.md
[Official Plugins]: ../reference/plugins/index.md
