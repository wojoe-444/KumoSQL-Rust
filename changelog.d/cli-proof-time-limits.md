### New

- **A time limit for each proof.** `--timeout-seconds N` (or `--timeout N`) stops a proof attempt of `prove`, `query-containment`, `difference`, `rewrite`, `optimize`, `fix`, `semantic-parity`, `model-reuse`, `shared-models`, `change-report`, `ci-check`, `report-map`, `replay` and `metrics consistency --prove`. A proof that is cut short is `unknown` and says so. `prove-backend` and `contracts-withdraw` take both names. In Rust, set `RunOptions::proof_timeout_seconds`, or use `kumosql_prover::deadline::each_attempt`.
- **`change-report` names the rows that may differ.** A modified model has `except_when`, a condition that covers every difference between the two versions, also when it may cover more rows than differ.
- **Checks you can save as Dataform assertions.** `stand-ins` lists the check query of each contract, and it and `fd-contracts` give each check as the source of an assertion file.
- `key-check --split left:COLUMN` or `right:COLUMN` lists the values whose rows find no partner in the join.
- `script-lineage --jobs` repeats, so a script and its child jobs can come from different exports.
- `metrics consistency --prove` takes `--search-trials`, `--search-rows` and `--search-seed`.

### Changed

- `kumosql_api`: `ScriptLineageArgs::jobs` is a list of files, `KeyCheckArgs` has `split`, `MetricConsistencyParams` has `search`, and `RunOptions` has `proof_timeout_seconds`.
