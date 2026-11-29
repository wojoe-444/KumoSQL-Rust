# Testing and benchmarks

Run the same workspace checks as [Rust CI](../.github/workflows/ci.yml) from the repository root.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
```

To investigate a smaller area, use `cargo test -p CRATE`. The workspace exercises the CLI, MCP, browser server, and libraries with local data and mocked services. The UI smoke test can also exercise an installed browser. See [UI smoke tests](ui.md#smoke-test) and the [Windows build notes](../README.md#windows).

## Shared prover canary

```sh
cargo test -p kumosql-prover --test prover_canary -- --nocapture
```

The canary covers shared Python proof cases and negative controls under both BigQuery parsing and optional extended syntax. See [the architecture notes](../ARCHITECTURE.md#python-reference) for the reference revision and what the canary measures. The [archived scoreboard](upstream/docs/scoreboard.md) and [eval inventory](upstream/docs/evals/README.md) give the Python project's historical results and corpus provenance.
