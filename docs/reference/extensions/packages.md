---
title: Packages
description: Bundled resource packages, package_roots, package.toml manifests, and installing external packages.
sidebar:
  order: 5
---

Resource packages bundle reusable declarative configuration, skills, prompts, themes, TUI presets, profiles, hooks, plugins, and `AGENTS.md` instructions using the same directory layout as `$XDG_CONFIG_HOME/ox/` (see [Directory Layout and Layering]) plus an optional `package.toml` manifest.

## Bundled Resource Packages

`ox` auto-discovers native resource packages containing `package.toml` at lowest precedence (`workspace > user config > explicit package_roots > bundled packages`), deduplicated by canonical path. Search locations load from lowest to highest precedence:

1. `<exe-dir>/packages/*`: extracted release archives
2. `<exe-dir>/../share/ox/packages/*`: Homebrew and FHS installs
3. `<dir>/ox/packages/*` for each entry in `$XDG_DATA_DIRS`: wrapped Nix and Home Manager packages, where earlier `XDG_DATA_DIRS` entries take precedence
4. `$XDG_DATA_HOME/ox/packages/*`: user data installs

Bundled packages load even without a user `config.toml`, and `ox doctor` reports all discovered packages.

`ox` ships with these bundled resource packages:

| Package      | Source                                    | Contents                                                                                                                                                    |
| ------------ | ----------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `default`    | [`packages/default/`][default-package]    | `ox`-specific resources shipped from this repository, including `/feedback` and the model-only `goal` skill for [`ox-plugin-goal`][ox-plugin-goal]          |
| `essentials` | [`hakulab/plugins`][hakulab-plugins-root] | Unopinionated workflow skills covering debugging, planning, design interrogation, session handoff, project onboarding, learning, and local session insights |

Release archives, Homebrew, the wrapped Nix package, and Home Manager include these bundled packages automatically, and `nix develop` exposes them via `XDG_DATA_DIRS`. Bare source builds (`cargo build` or `cargo run`) compile only workspace binaries without staging bundled packages under `<exe-dir>/packages/`. For bare source builds, work inside `nix develop`, add package directories to `package_roots`, or link them under `$XDG_DATA_HOME/ox/packages/`, and check active packages with `ox doctor`.

## Package Roots

`package_roots` in `config.toml` lists directories loaded in list order before user configuration.

If you list a bundled package in `package_roots`, even through a symlink, `ox` loads it only at its first explicit position, giving it precedence over automatically discovered packages.

Package roots follow these rules:

- **Path resolution**: Relative package root paths resolve against the configuration root directory. Symlinks are followed, and roots are deduplicated by canonical path.
- **Reusable definitions**: Package roots supply named providers, models, profiles, hooks, plugins, and converters, along with overridable `[mcp]`, `[guard]`, `[compaction]`, `[tui]`, `[statusline]`, and `[keybindings]` defaults, without taking over user-global preferences or security boundaries.
- **Resource discovery**: `skills/`, `prompts/`, and `AGENTS.md` are discovered across bundled packages, explicit `package_roots`, and the user configuration root, deduplicated by canonical path (see [Skills] and [System Prompt] for precedence order).
- **Disallowed keys**: Package roots cannot set user-scoped, security, or chaining keys: `default_model`, `default_profile`, `max_stop_blocks`, `max_parallel_tool_calls`, `session_mode`, `theme`, `attachments.policy`, `attachments.max_bytes`, `package_roots`, `sandbox`, `acp`, or `daemon`. Setting any of these returns a configuration error.

## `package.toml` Manifest

```toml title="package.toml"
name = "default"
version = "0.4.0"
description = "Official bundled resources for oxide-code"
license = "MIT"
authors = ["hakulab"]
homepage = "https://ox.hakula.xyz"
repository = "https://github.com/hakulab/oxide-code"
min_ox_version = "0.4.0"
```

All fields are optional, and unknown keys are ignored for forward compatibility:

| Field            | Type       | Default        | Description                                           |
| ---------------- | ---------- | -------------- | ----------------------------------------------------- |
| `name`           | `string`   | directory name | Human-readable package name                           |
| `version`        | `string`   | None           | Semantic version of the package                       |
| `description`    | `string`   | None           | Short summary of the package                          |
| `license`        | `string`   | None           | SPDX license identifier                               |
| `authors`        | `string[]` | `[]`           | Package authors                                       |
| `homepage`       | `string`   | None           | Package homepage URL                                  |
| `repository`     | `string`   | None           | Source repository URL                                 |
| `min_ox_version` | `string`   | None           | Minimum `ox` semantic version required by the package |

If the running version of `ox` is older than `min_ox_version` or the declared version is invalid, `ox` logs a warning and continues loading the package. `ox doctor` reports the same warning.

## Installing Additional Packages

Install additional packages from [`hakulab/plugins`][hakulab-plugins-root] or any custom repository on demand:

- **Explicit `package_roots` in `config.toml`**: Clone the repository and add each package directory to `package_roots`.

  ```toml title="config.toml"
  package_roots = ["/path/to/plugins/plugins/hakula-languages"]
  ```

- **User data directory (`$XDG_DATA_HOME/ox/packages/<name>`)**: Copy or symlink a directory containing `package.toml` into `$XDG_DATA_HOME/ox/packages/<name>` so `ox` auto-discovers it without changing `config.toml`.

- **Home Manager (`programs.oxide-code.resourcePackages`)**: Bundle flake-pinned packages declaratively onto `ox`'s `XDG_DATA_DIRS` (see [Nix]).

  ```nix
  programs.oxide-code.resourcePackages = {
    hakula-languages = "${inputs.plugins}/plugins/hakula-languages";
  };
  ```

[default-package]: ../../../packages/default/
[Directory Layout and Layering]: ../core/configuration.md#directory-layout-and-layering
[hakulab-plugins-root]: https://github.com/hakulab/plugins
[Nix]: ../../guides/nix.md#home-manager
[ox-plugin-goal]: ../../../plugins/ox-plugin-goal/README.md
[Skills]: skills.md
[System Prompt]: ../core/system-prompt.md
