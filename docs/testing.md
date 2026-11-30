# Testing

`oxide-code` separates fast offline tests from opt-in live provider tests.

## Offline Tests

Run the full offline test suite across all workspace crates:

```bash
cargo test --all-targets
```

- Mock HTTP wire traffic with `wiremock` and isolate filesystem state with `tempfile`.
- Exercise command hooks and stdio JSON-RPC plugins over real child processes or pipe harnesses so framing, timeouts, and exit codes are verified.

## Live Provider Tests

Opt-in integration tests in `crates/ox-core/tests/live.rs` verify streaming completions and tool-call round-trips against a real LLM endpoint. They are marked `#[ignore]` so default `cargo test` runs stay offline and deterministic.

Run them with a local TOML configuration file (any valid `ox` config, never committed to the repository):

```bash
OX_LIVE_CONFIG=/path/to/config.toml cargo test -p ox-core --test live -- --ignored --nocapture
```

- `OX_LIVE_CONFIG` (required): path to the TOML configuration file defining providers and models.
- `OX_LIVE_MODEL` (optional): model alias to test, overriding `default_model` in the config file.
