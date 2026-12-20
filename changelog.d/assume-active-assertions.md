### Changed

- **Refactors assume enabled assertions pass.** `reduce`, `verify`, `apply-plan`, `consolidate` and `model-reuse` now let a proof rest on a declared unique key or NOT NULL column that an enabled, retained Dataform assertion states, assumed to pass. Such a proof is reported as `proof_outcome: "conditional"`, every fact it rests on is listed in `fact_dependencies` and `assumptions` with its assertion, and `fact_admission` reports what was assumed and what was withheld. A disabled or computed-disabled assertion, a dropped one, a declaration alone and a fact a contract records as failed are never assumed. `--strict-admission` (`--no-assume-assertions`) or `refactor_admission: strict` in `kumosql.yaml` restores the previous behaviour.

### New

- **Admission flags on the refactor commands.** `--data <refuse|authorize|require_check_sql>`, `--contracts` and `--strict-admission` on `reduce`, `verify`, `apply-plan`, `consolidate` and `model-reuse` (plus `--admit universal,data` on `consolidate` and `model-reuse`; `reduce`, `verify` and `apply-plan` already take `--admit`), the `refactor_admission` config key, `kumosql_api::RefactorAdmission`, and the matching Python keyword arguments.
- **Active-assertion contracts.** `contracts-admit --policy active_assertions` (or `--assume-assertions`) admits enabled assertion contracts as conditional facts, with `--data require_check_sql` for their check SQL; `prove --contracts FILE --assume-assertions` lets a proof rest on them under the rule `data.assume_assertion`.
