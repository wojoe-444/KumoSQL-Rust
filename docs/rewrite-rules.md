# SQL proofs and rewrites

Use a proof when you need to know whether two queries return the same rows, including duplicates. Add `--respect-row-order` when order is part of the contract. SQL inputs accept a file, literal SQL, or `-` for standard input. Provide schema facts with `--schema FILE` when the proof depends on types or constraints.

```sh
kumosql prove-sql-equivalent before.sql after.sql --conditional --json
kumosql prove-sql-smt before.sql after.sql --timeout-ms 5000
kumosql rewrite-sql --list-rules
kumosql rewrite-sql before.sql -r canonical --check-idempotence -o cleaned.sql
```

Treat a conditional verdict as a checklist. Inspect the stated conditions and run any accompanying checks before relying on the result. A counterexample demonstrates a difference for its inputs. An unknown result leaves the question open. `--verifier-sql FILE` on `prove-sql-equivalent` can produce a bag comparison for a chosen dataset.

The built-in constraint prover accepts `--extended-syntax` for certain Spark and Calcite forms and `--exact-arithmetic` for supported arithmetic under stated assumptions. On timeout it can return `unknown` with `timed_out`. Optional runtimes are available through `prove-sql-sqlsolver`. Check them with `kumosql prove-sql-sqlsolver --check` for SQLSolver or `kumosql prove-sql-sqlsolver --check --backend z3` for an external Z3 executable. Coverage depends on the backend.

`canonical` runs the compatible cleanup rules to a fixed point. You can also select individual rules with repeated `-r` options. By default the command withholds a rewrite that fails verification. An optional synthetic check compares generated cases locally. An optional BigQuery planning check compares planner results and schemas. Each provides evidence on the cases or planning properties it checks.

See the [proof and rewrite command reference](../README.md#sql-and-proofs) and the [upstream rule catalog](upstream/docs/rewrite-rules.md) for the original rule rationale.
