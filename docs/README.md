# Documentation

Living documentation for `oxide-code` (`ox`) v0.2.

## Index

- **Architecture**

  - [Overview](architecture/overview.md) — Workspace crate layout and dependency boundaries
  - [Plugins](architecture/plugins.md) — External extension protocols (command hooks, stdio JSON-RPC plugins, declarative packages)

- **Reference**

  - [Configuration](reference/configuration.md) — `config.toml` schema (providers, model catalog, workload tiers, hooks, plugins, skills, roles)
  - [CLI](reference/cli.md) — CLI flags, subcommands, and environment variables

- **Contributor Rules**

  - [Conventions](conventions.md) — Repository-specific Rust, testing, Git / GitHub, and verification rules

## Documentation Rules

To prevent documentation bloat and drift:

- **~300-line soft cap**: Keep each document concise and focused (under ~300 lines). When a topic outgrows its file, split it into a focused sibling page under `architecture/` or `reference/`.
- **RFCs go to GitHub Issues**: Architectural proposals, research surveys, and design drafts belong in GitHub issues (for example, RFC #913), not in `docs/`.
- **Document shipped behavior only**: Only record behavior, flags, schemas, and protocols that exist in the codebase. Update the affected living doc in the same PR whenever behavior changes.
