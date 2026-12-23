---
title: Conventions
description: Repository-specific architecture, boundary, and documentation rules for oxide-code.
---

Shared rules live upstream so they stay consistent across repositories:

| Area                                          | Source                           |
| --------------------------------------------- | -------------------------------- |
| CI, GitHub, Nix, and releases                 | [hakulab/devkit][devkit]         |
| Writing, code design, testing, and delegation | [hakulab/agents.nix][agents-nix] |
| Rust, spelling, and Git workflow skills       | [hakulab/plugins][plugins]       |

This page records only the rules specific to `oxide-code`.

## Architecture and Boundaries

- **Minimal core**: Keep `ox-core` small and free of terminal UI dependencies. Follow the one-way dependency graph in [Architecture Overview][dependency-boundaries] and the design criteria in [Architectural Principles].
- **Out-of-process extensions**: [Official plugins][Official Plugins] under `plugins/` are standalone executables with no Rust crate dependency on `ox-core` internals.

## Documentation

- **Shipped behavior only**: Record only behavior, flags, schemas, and protocols that exist in the codebase. Add `docs/reference/` pages and additional `docs/architecture/` pages in the PR that ships the feature, and update affected docs in the same PR as behavior changes.
- **Focused pages**: Scope each page to a single topic. Split genuinely broad topics into focused sibling pages under `architecture/` or `reference/`, and never compress code blocks, JSON examples, or formatting just to shrink line count.
- **Visual previews**: Prefer deterministic static or animated `.webp` previews generated via `ox-tui-previews` (`scripts/render-previews.nu`) for TUI layouts and multi-step interactions, keeping prose focused on behavior and constraints the preview cannot show.
- **RFCs in GitHub Issues**: Track design proposals and surveys as GitHub issues (`rfc`, `design` labels).

[agents-nix]: https://github.com/hakulab/agents.nix
[Architectural Principles]: architecture/principles.md
[dependency-boundaries]: architecture/overview.md#dependency-boundaries
[devkit]: https://github.com/hakulab/devkit
[Official Plugins]: reference/plugins/index.md
[plugins]: https://github.com/hakulab/plugins
