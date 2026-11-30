# Conventions

Shared engineering, writing, Git, and review rules live in `devkit` and `agents.nix`. This document defines only the conventions specific to `oxide-code` v0.2, prioritizing minimalism, readability, and long-term extensibility.

## Design Principles

- **Minimalism first**: Keep the core small and auditable. Prefer deleting or externalizing code over adding flags or special cases.
- **DRY where warranted**: Extract shared abstractions when multiple wire adapters, tools, or protocol handlers share the same invariant, and avoid speculative indirection for single-use code.
- **Strict crate boundaries**: Respect the one-way dependency graph in [Architecture Overview](architecture/overview.md#dependency-boundaries). Keep `ox-core` free of terminal UI dependencies.

## Rust

- **Workspace lints**: `unsafe_code = "deny"` and Clippy `pedantic` are enforced at the workspace level (`Cargo.toml`). Never silence a lint with `#[allow(...)]` without a `reason = "..."`.
- **Error handling**: Use `thiserror` for structured library errors in `ox-core` and `ox-tui`, and `anyhow` at the `ox` binary boundary. Avoid `unwrap()` and `expect()` in production code.
- **Strings and literals**: Prefer multiline string literals (raw strings `r#"..."#` or `indoc!`) and minimize escape sequences for prompts, JSON fixtures, and SQL.
- **Spelling**: Add new domain terms and identifiers (including those in Rust sources) to `.cspell/words.txt` in alphabetical order.

## Testing

- Prefer deterministic unit and integration tests over live network calls. Mock HTTP wire traffic with `wiremock` and isolate filesystem state with `tempfile`.
- Use `insta` snapshots for TUI layout and formatting regressions where visual structure matters.
- Exercise extension protocols (command hooks and stdio JSON-RPC plugins) end-to-end over real child processes or pipe harnesses so framing, timeouts, and exit codes are verified.

## Git and GitHub

- **RFCs live in GitHub issues**: Architectural proposals and subsystem designs are tracked as RFC issues on GitHub (for example, RFC #913), not as design documents under `docs/design/`.
- **Living docs only**: Follow the directory structure and anti-bloat rules in [docs/README.md](README.md). Update the affected living docs in the same PR whenever a change alters crate boundaries, protocols, configuration schemas, CLI flags, or repo conventions.
- **Pre-commit hooks**: In each new checkout or worktree, run `nix develop -c true` once to install the hooks. Never bypass hooks with `--no-verify` or `PREK_ALLOW_NO_CONFIG`.

## Verification

Run after implementation and before review:

```bash
nix develop -c run-hooks   # Format, spelling, and Clippy across all targets
cargo build                # Build workspace
cargo clippy               # Lint without test targets
cargo doc --no-deps        # Check rustdoc lints
cargo llvm-cov             # Run tests and check coverage
cargo deny check           # Check dependencies when Cargo.toml or Cargo.lock changes
```
