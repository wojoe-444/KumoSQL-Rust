### New

- **Work budget and proof cache for `minimize`.** `kumosql minimize` takes `--work-budget UNITS` and `--proof-cache DIR` like `reduce`; the report adds `work_budget`, `work_units` and `proof_cache` with the hit rate.
- **Records on per-output proofs.** Proved outputs of `reduce`, `minimize`, `verify`, `apply-plan` and `consolidate` carry a `record` (`kumosql/output-proof-record/v1`): version, commit, method, assumptions and fingerprints of the before and after SQL. It holds no SQL.
- **Python.** `prove(record=...)`, and `work_budget`, `max_attempts`, `resume` and `proof_cache` for `reduce` and `work_budget` and `proof_cache` for `minimize`.

### Changed

- **Work budgets count counterexample trials.** The counterexample search spends one work unit per trial, so a budget bounds it too; a cut search never reports a proof.
