# SQL proofs and rewrites

Use `kumosql::prover::prove_equivalent` for a direct equivalence check and `ProveOptions` for proof limits, optional extended syntax, and declared schema facts. Inspect the returned status and evidence. A conditional proof is valid only under its stated conditions.

`kumosql::prover::smt::prove_equivalent_smt` exposes the constraint-based prover and accepts a timeout and exact-arithmetic options. The optional Z3 and SQLSolver interfaces are under `kumosql::prover::z3` and `kumosql::prover::sqlsolver`.

## Why a refactor stays unproven

An unproven result carries its reason. Three causes are the caller's to settle:

- **No schema.** Without declared columns the prover cannot tell which table owns a `USING` column when several tables precede the join, or whether a `GROUP BY` name is a select alias or a column. Declare the tables with `ProverSchema` and `TableSchema` (columns, and unique keys where they hold) and pass it with `ProveOptions::with_schema`. A declared key or foreign key belongs to the table it was declared for. Project, dataset and table names are case-sensitive, so `sales.customers`, `sales.Customers` and `other-proj.sales.customers` are three tables. A query may leave out leading parts of a registered name (`sales.customers` for `p.sales.customers`) when exactly one registered table ends that way, but never adds a project the declaration does not name. Column names and aliases stay case-insensitive.
- **Tie-dependent results.** `ROW_NUMBER`, `LAG`, `FIRST_VALUE` and other positional windows, `ANY_VALUE`, `ARRAY_AGG` without a deciding `ORDER BY`, and `LIMIT` inside a subquery return different rows when ties break differently. They are proven when a declared unique key covers the ordering. When the data has no such key, set `ProveOptions::same_tie_breaking` to prove a pair that computes them from the same rows on the assumption that tied rows break the same way in both queries. Each such proof lists that assumption and the site it covers. Volatile calls (`RAND`, sampling, approximate aggregates) are never covered.
- **Unsupported constructs.** `UNNEST`, `PIVOT`/`UNPIVOT`, `NATURAL JOIN` and a few others are not normalized yet, so a query that holds one is not proven even when the change leaves it untouched.

`SELECT * REPLACE` and `FULL JOIN ... USING` are normalized. A name replaced by `REPLACE` that is then read by `GROUP BY`, `HAVING`, `QUALIFY` or `ORDER BY` is not proven.

Use `kumosql::rewrite::apply_rule` for one rule or `apply_rules` for a sequence. The result contains the resulting SQL and the verification of each step. Check `success()` before accepting the output. Use `check_idempotence` to test that a second application leaves the result unchanged.
