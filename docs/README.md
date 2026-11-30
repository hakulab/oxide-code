# Documentation

Living documentation for `oxide-code` (`ox`).

## Index

| Section      | Document                             | Topic                                                                  |
| ------------ | ------------------------------------ | ---------------------------------------------------------------------- |
| Architecture | [Overview](architecture/overview.md) | Workspace crate layout and dependency boundaries                       |
| Contributor  | [Conventions](conventions.md)        | Repository-specific architecture, testing, RFC, and verification rules |

## Rules

- **Document shipped behavior only**: Record only behavior, flags, schemas, and protocols that exist in the codebase. Add `docs/reference/` pages and additional `docs/architecture/` pages in the PR that ships the feature.
- **Keep pages focused**: Keep each document under ~300 lines. When a topic outgrows its page, split it into a focused sibling page under `architecture/` or `reference/`.
- **RFCs live in GitHub Issues**: Track design proposals and surveys as GitHub issues (`rfc`, `design` labels).
