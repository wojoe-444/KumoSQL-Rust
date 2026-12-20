### Changed

- **Consolidated integration test binaries.** Collapsed per-file `crates/*/tests/*.rs` integration test binaries across `kumosql-api`, `kumosql-cli`, `kumosql-prover`, `kumosql`, `kumosql-eval`, `kumosql-sql`, `kumosql-pipeline`, `kumosql-rewrite`, `kumosql-types`, and `kumosql-duckdb` into one `tests/integration/main.rs` harness per crate (preserving `--test certificate` in `kumosql-prover` for `proof-ledger.yml` and `--test oracle` in `kumosql-lineage`), cutting workspace integration test binaries from 106 to 24 and sharply reducing link time and `target/` disk usage.
