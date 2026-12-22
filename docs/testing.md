# Testing and benchmarks

Run the same workspace checks as [Rust CI](../.github/workflows/ci.yml) from the repository root.

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
```

Pull requests run a subset on Ubuntu: rustfmt, clippy, the library unit tests of every crate, and the `kumosql-cli` and `kumosql-api` integration tests.

```sh
cargo nextest run --locked --workspace --lib --test integration \
  -E 'not kind(test) | package(kumosql-cli) | package(kumosql-api)'
```

The other crates' integration tests, `--all-features`, doc tests, the 10,000-script lineage oracle, the language server check, the feature profiles, Windows and macOS run nightly and on manual dispatch.

`scripts/check-feature-profiles.sh all` checks the `kumosql` features one by one, the example applications for each [feature profile](feature-profiles.md), their dependency counts and release sizes.

To investigate a smaller area, use `cargo test -p CRATE`. Before pushing a change, follow [Local testing](../AGENTS.md#local-testing): unit and integration tests of each touched crate, plus the CLI integration test for the changed commands. The workspace exercises the Rust APIs and MCP protocol with local data and mocked services. See the [Windows build notes](../README.md#windows).

## Lean SQL and SQLX checks

Run `python3 -ISB experiments/check_lean.py` with Lean 4.24.0 on PATH to check the Lean modules and replay Rust observations from tracked SQL and SQLX files and synthetic tables. See the [proof coverage and assumptions](../experiments/sql-foundations/behavior/README.md). Cargo users do not need Lean.

## Shared prover canary

```sh
cargo test -p kumosql-prover --test integration prover_canary -- --nocapture
```

The canary covers shared Python proof cases and negative controls under both BigQuery parsing and optional extended syntax. See [the architecture notes](../ARCHITECTURE.md#python-reference) for the reference revision and what the canary measures. The [archived scoreboard](upstream/docs/scoreboard.md) and [eval inventory](upstream/docs/evals/README.md) give the Python project's historical results and corpus provenance.

## GoogleSQL compliance fixtures

```sh
cargo test -p kumosql-googlesql-fixtures
cargo run -p kumosql-googlesql-fixtures --example inventory -- /path/to/googlesql --json inventory.json
```

The development-only [`kumosql-googlesql-fixtures`](../crates/kumosql-googlesql-fixtures/README.md) crate reads the GoogleSQL compliance tests at the archived pin for the type, evaluator and translation scorers. The default tests use a small checked-in sample of unmodified upstream files. The full inventory reads an explicit local checkout that you fetch separately, refuses any file whose hash differs from the recovered manifest, and counts cases by file, historical split and exclusion reason. Neither command uses the network.

## Offline regression benchmark

```sh
cargo test -p kumosql-regression-bench
cargo run -p kumosql-regression-bench --example bench -- --id bq_edge:qualify-05 --details
```

The development-only [`kumosql-regression-bench`](../crates/kumosql-regression-bench/README.md) crate restores small, pinned samples of the archived real-project, engine-suite and BigQuery-behaviour evals: public Dataform projects and BigQuery SQL, SQLite SQLLogicTest queries, BigQuery edge cases and BigQuery Utils UDF tests. It parses, formats, types, loads and rewrites each case, runs the executable ones with `kumosql-eval` against independent expectations, and counts outcomes by family and held-out split against a recorded baseline. Every failure must be in its adjudication ledger. Extended runs take explicit local inputs, are bounded and resume from a record log. Nothing uses the network.

## Four-mode proof harness

```sh
cargo test -p kumosql --test integration four_mode_harness -- --nocapture
```

Runs the same BigQuery pairs with SQL alone, names and types, assertion-free project definitions and explicit contracts, and prints per-family denominators for each mode, raw and credited. See [the harness guide](four-mode-harness.md) for the fixture format and scoring rules.

## Proof challenge

```sh
cargo test --offline -j 2 -p kumosql --test integration proof_challenge -- --nocapture
```

Runs the harness's successful proofs and targeted rules on seeded synthetic databases with `kumosql-eval`, and checks each listed premise on the data. The run fails on an in-domain counterexample or an unsafe automatic admission that the known-issue ledger does not list. Add `--ignored` for the extended run. See [the proof challenge guide](proof-challenge.md).

## Upstream regression intake

```sh
cargo test --offline -j 2 -p kumosql --test integration upstream_intake -- --nocapture
```

Validates the review records of other engines' fixes, checks each accepted pair for duplicates and held-out exposure, and replays it with both evaluators and the four-mode scoring. See [the intake guide](upstream-regression-intake.md).

## Lineage execution oracle

Ordinary `cargo test` / `cargo nextest run` runs a fast 64-script smoke slice at `opt-level = 0`. Run the full 10,000-script (48 datasets each) soundness oracle using the dedicated `oracle` profile (which optimizes `kumosql-sql`, `kumosql-eval`, and `kumosql-lineage` at `opt-level = 2` without slowing down normal dev builds):

```sh
cargo test --locked --profile oracle -p kumosql-lineage --test oracle -- --ignored
# or with cargo-nextest:
cargo nextest run --locked --cargo-profile oracle -p kumosql-lineage --test oracle --run-ignored ignored-only
```
