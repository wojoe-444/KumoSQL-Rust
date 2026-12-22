### New

- **Contracts for `ties`, `check` and `simplify-fd`.** They take `--contracts`, a contract manifest or a saved `facts` report, as `prove` does. `ties` also takes `--project` and `--compiled`.
- **Keys of the tables `minimize` reads.** `--facts` and `--facts-json` state unique keys and `NOT NULL` columns of the tables outside the map. A step rests on them only with `--admit data`.
- **Functional dependency contracts in proofs.** `fd-contracts` prints `table_facts`, and `prove --facts` and `simplify-fd --fds` take the saved report. For a `pick` contract it also prints the query that was judged and what the verdict assumes.
- **`optimize` says what it assumed.** `assumptions` lists the declared facts behind `steps`, and `--candidates` now includes the forms with one clause deleted.

### Changed

- **`--admit data` with `--data refuse` or `--data require_check_sql` is refused.** The two contradict each other, and `--admit data` used to win without saying so.
- **Rust API.** `ties` and `simplify_fd` take a `contracts` path, and `CheckArgs`, `MinimizeRules` and the requests for `ties` and `simplify-fd` have new fields. `ReduceOptions` assumes the facts that assertion files state about sources.

### Fixed

- **Assertion files about sources count as facts.** A `type: "assertion"` file that checks a declared source was read by `facts` and `assertions` but ignored by proofs. `prove --project`, `prove-models`, `consolidate`, `reduce`, `verify`, `apply-plan` and `plan-refactor` now use its key or `NOT NULL` column, and list it as assumed.
- **A declared key no longer blocks a proof that does not need it.** `reduce` and `minimize` prove such a step again without the key, so it is admitted without an assumption.
