# Getting started with KumoSQL-Rust

From the root of the Rust checkout, install the CLI with Cargo. The workspace declares Rust 1.80 as its minimum version. See the [Windows build notes](../README.md#windows) for linker setup.

```sh
cargo install --locked --path crates/kumosql-cli
kumosql --help
```

To run the CLI from the checkout without installing it, use `cargo run --locked -p kumosql-cli --` followed by the same arguments.

## Prove a small SQL change

```sh
kumosql prove-sql-equivalent "SELECT 1 + 2 AS n" "SELECT 3 AS n" --json
```

Read the verdict. Exit code `0` means the prover established equivalence, `2` means it found no proof or hit an error, and `3` means the proof has conditions. See [proofs and rewrites](rewrite-rules.md) for checking those conditions.

## Rewrite or run a local query

Save this query as `query.sql`.

```sql
SELECT 1 AS n
```

```sh
kumosql rewrite-sql query.sql -r canonical --check-idempotence -o query.clean.sql
kumosql eval query.sql --json
```

The first command writes a checked SQL file. The evaluator prints local results and needs no warehouse credentials. To query a CSV, use `eval --table NAME=FILE` or follow the [query runner guide](query-runner.md).

## Open a Dataform project

Run these commands from the repository root to use the checked-in Dataform fixture.

```sh
kumosql pipeline-report crates/kumosql-pipeline/tests/fixtures/job_lineage/dataform -o report.json
kumosql ui --offline --project crates/kumosql-pipeline/tests/fixtures/job_lineage/dataform
```

Use the report to inspect model dependencies and column lineage. The second command opens the local browser UI for the same project. See [pipeline analysis](pipeline-analysis.md) to add scheduled jobs and [the UI guide](ui.md) to run a smoke test.
