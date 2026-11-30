# AGENTS.md: oxide-code

oxide-code (`ox`) v0.2.0-alpha.1 is a minimal Rust core AI coding agent harness with external extension protocols. This file adds oxide-code's repository-specific requirements to the shared instructions in `devkit` and `agents.nix`. Open GitHub issues (including RFC issues) track planned work and design proposals.

## Living Documentation

See [docs/README.md](docs/README.md) for the full index and anti-bloat rules (~300-line soft cap per doc, RFCs go to GitHub Issues, document shipped behavior only):

| Document                                               | Covers                                                                                                                       |
| ------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------- |
| [Architecture Overview](docs/architecture/overview.md) | Crate layout (`ox-core`, `ox-tui`, `ox`, `plugins/ox-plugin-mcp`) and dependency boundaries.                                 |
| [Plugins](docs/architecture/plugins.md)                | External extension protocols (command hooks, stdio JSON-RPC plugins, declarative packages).                                  |
| [Configuration](docs/reference/configuration.md)       | `config.toml` schema: multi-wire providers, data-driven model catalog and workload tiers, hooks, plugins, skills, and roles. |
| [CLI](docs/reference/cli.md)                           | CLI flags, subcommands, and environment variables.                                                                           |
| [Conventions](docs/conventions.md)                     | Repo-specific Rust, testing, Git / GitHub (RFC issues), and verification rules.                                              |

For releases, also read [RELEASING.md](RELEASING.md).

## Rules for Every Change

- Run pre-commit hooks on every commit. In each new checkout or worktree, run `nix develop -c true` once to install the hooks. Never bypass hooks with `--no-verify` or `PREK_ALLOW_NO_CONFIG`.
- Run the [Verification](#verification) commands before review.
- Add new words (including Rust identifiers) to `.cspell/words.txt` in alphabetical order.
- Update whatever the change makes stale: `README.md`, `SECURITY.md`, the living docs under `docs/`, open GitHub issues, and `nix/home-manager.nix` when `ox` reads a new file from the user config directory.
- Record uncertain design choices (with the option taken) in the main worktree's gitignored `.agents/plans/questions.md`, raise them together in the next reply, and delete each entry once answered.

## Verification

```bash
nix develop -c run-hooks   # Run hooks, including rustfmt, cspell, and Clippy
cargo build                # Build workspace
cargo clippy               # Lint without test targets
cargo doc --no-deps        # Check rustdoc lints
cargo llvm-cov             # Run tests and check coverage
cargo deny check           # Check dependencies when they change
```
