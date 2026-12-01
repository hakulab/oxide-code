# Documentation

Documentation for `oxide-code` (`ox`) is organized into three user-facing buckets plus contributor guides:

- **`guides/`** — Task-oriented tutorials and workflows for getting started and using `ox`.
- **`reference/`** — Exact specifications for CLI flags, configuration schemas, and extension protocols (added alongside the features that ship them).
- **`architecture/`** — Internal design, crate layout, and dependency boundaries.

## Guides

| Document                                     | Topic                                                         |
| -------------------------------------------- | ------------------------------------------------------------- |
| [Getting Started](guides/getting-started.md) | Building `ox`, configuring providers, CLI usage, and sessions |

## Architecture

| Document                             | Topic                                            |
| ------------------------------------ | ------------------------------------------------ |
| [Overview](architecture/overview.md) | Workspace crate layout and dependency boundaries |

## Contributor

| Document                      | Topic                                                         |
| ----------------------------- | ------------------------------------------------------------- |
| [Conventions](conventions.md) | Repository-specific architecture, RFC, and verification rules |
| [Testing](testing.md)         | Offline test suites and opt-in live provider tests            |
