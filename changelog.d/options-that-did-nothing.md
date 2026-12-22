### New

- `certificate` makes a small proof certificate for one rewrite, and `--check` says whether a saved one still holds for the queries and the schema you give.
- `verify`, `apply-plan` and `plan-refactor` take `--proof-cache`. `apply-plan` and `plan-refactor` also take `--work-budget`, `--max-sql-bytes`, `--include-generated` and `--migrate-assertions`, and `verify` takes `--max-seconds`.
- `semantic-parity --now` uses contracts that have an expiry date.
- `lineage` and `coverage` say where each gap is, in `gap_details`. `lineage`, `impact` and `warehouse-lineage` count the jobs they read and left out, in `jobs_read`.
- `lineage` and `impact` with `--format ndjson` end with an `incomplete` record when something could not be read.
- Reports name input that matched nothing: `usage_unmatched` in `verify`, `apply-plan` and `plan-refactor`, `unmatched_external_consumers` in `impact`, `unmatched_attributes` in `column-docs`, `excluded_contracts` in `semantic-parity` and `malloy_not_read` in `semantic-coverage`.
- `untangle --compare` lists the cycles of the second state, `measured-savings` counts the jobs behind its figures, `minimize` counts the proofs that ran out of time, `shared-logic` counts the proposals it did not verify, and `reconcile-sql` explains its rules. `plan-refactor` prints the facts and stand-in rewrites its plan rests on.
- The `catalog` gate of `semantic-coverage` and the `regression` gate of `measured-savings` name what tripped them.

### Changed

- An option that would have no effect is now an error. Examples are `advisor --budget-bytes` without `--jobs`, `untangle --today` without `--suppressions`, `--json-link` without `--format markdown`, `--sample-limit` without `--include-samples`, and `--tolerance` without `--fail-on-regression`.
- A table that is not in the project is an error in `--assume-grain`, `--role` and `warehouse-lineage --target`. A `--target` with `*` may still match nothing.

### Fixed

- `reduce` and `minimize` name the table of `--keep`, `--pin` or `--protect` that does not exist.
- `warehouse-lineage` refuses a `--window-start` or `--window-end` that is not a time.
