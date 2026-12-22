# Functional dependencies in grouping, proofs and tie determinism

A functional dependency (FD) `X -> Y` on a table says: rows that agree on the columns `X` agree on the columns `Y`. KumoSQL uses an FD, only when you declare or admit it, to simplify `GROUP BY`, `PARTITION BY` and `DISTINCT`, to prove grouping rewrites equivalent, and to decide whether a `ROW_NUMBER()` or `ANY_VALUE()` result depends on how ties are broken. Every use lists the exact FD it rests on.

Everything runs locally. Nothing here reads data, opens a connection or sends anything anywhere.

## What an FD says (and does not)

* **An FD is not a key.** It holds on duplicate identical rows. `(a) -> (b)` allows `(1, 10)` twice, so `SELECT DISTINCT a, b` is **not** the same as `SELECT a, b`. Only a unique key removes `DISTINCT`.
* **`NULL`s.** Dependents agree null-safe (`IS NOT DISTINCT FROM`): `(1, NULL)` and `(1, 5)` violate `a -> b`, and `(1, NULL)` twice does not. The determinant is matched null-safe by default; with `determinant_matching: sql` rows whose determinant contains `NULL` are exempt from the FD, so it is used only where the determinant columns are known `NOT NULL` (declared, or filtered with `IS NOT NULL`).
* **Scope.** An FD may hold only on some rows (`where` / `.scoped("c = 1")`). It is used only by a query that applies the same conjunct to that table, compared by canonical text. There is no implication between filters: `c > 10` does not satisfy a scope of `c > 5`.
* **Partial determinants.** `(a, c) -> b` says nothing about grouping by `a` alone.

`FunctionalDependency::violation_sql(table)` returns a query that yields no rows exactly when the FD holds, with the null semantics above. Use it to check an FD against your data (it is also the check the test suite runs).

## Declaring an FD

* Prover schema: `TableSchema::with_functional_dependency(FunctionalDependency::new(["a"], ["b"]).scoped("c = 1"))`, or the `functional_dependencies` list in a schema JSON.
* Contracts: a `functional_dependency` fact in a [contract manifest](contracts.md) is converted by the bridge when it is admitted under the policy, scope and matching included. A hypothesis is not admitted and licenses nothing.
* Typed FD contracts: an `entity` [`kumosql/fd-contract/v1`](contracts.md#typed-fd-contracts-kumosqlfd-contractv1) contract converts with `FdContract::to_prover_fd`. A dependent declared `ignore_nulls` in `dependent_null_semantics` (its `NULL`s never conflict) is left out of the FD, because the null-safe agreement above does not hold for it; `null_is_value` and `not_null` dependents are kept. A contract whose every dependent is `ignore_nulls` gives no FD.
* Command line: `simplify-fd --fds FILE` and `prove --facts FILE` read `{"table": {"functional_dependencies": [{"determinant": [...], "dependent": [...]}]}}`. A saved `kumosql fd-contracts` report is such a file: its `table_facts` hold what the `entity` contracts state.

## What the prover derives

`fd::select_rules` closes the declared FDs under Armstrong's axioms (`FdSet::closure`) together with FDs the query itself implies:

* a unique key determines every column of its table;
* `col = constant` and `col IS NULL` make `col` constant (`{} -> col`); `a = b` gives both directions;
* an equi-join to a unique key of the joined table (an `INNER` join may carry extra `ON` conjuncts; a `LEFT` join only if they read just the joined table);
* deterministic functions of determined columns (volatile, routine, aggregate, window, subquery and lambda expressions are refused);
* the null-supplying side of an outer join keeps declared FDs and keys only when the determinant is nonempty and its columns are `NOT NULL`.

Equality rules for filters and joins require matching known scalar types. Supply column types with `TableSchema::with_types` and use `ProverSchema::tie_facts` for tie analysis. Unknown types, untyped parameters and strings with unverified collation cannot establish equality rules. `IS NULL` works independently of type.

Scoped premises identify the declaration by its one-based position in the table?s FD list. They omit filter text and literals and record any required non-null facts. Closure paths are reported (`Closure::explain`), so a proof names each FD it used.

## Uses

### `GROUP BY` / `PARTITION BY` / `DISTINCT` (`fd_rewrite`)

`simplify_sql(sql, &schema, &SimplifyOptions::default())` returns a `Simplification` with the new query, the rewrites applied, the ones declined with a reason, and the premises.

* `GROUP BY k, dep` becomes `GROUP BY k`, and `dep` in the select list becomes `ANY_VALUE(dep)` (or `MAX`, which the in-repo evaluator can run; `Representative`). Aggregates of a determined column are canonicalized.
* `SELECT DISTINCT k, dep` becomes a `GROUP BY k` with a representative for `dep`. `DISTINCT` is dropped only when a unique key determines every source.
* The last `GROUP BY` column is never removed (the query would become a global aggregate, which returns a row for an empty input). `FLOAT64` dependents are refused, an unknown type adds an assumption, and `ROLLUP`/`CUBE`/`GROUPING SETS`, `QUALIFY`, windows beside `GROUP BY` and subqueries are declined.
* `GROUP BY`, `PARTITION BY` and `DISTINCT` compare values under the column's collation or float classes, while keys and dependencies are about values. Under `und:ci` the rows `('A', 1)` and `('a', 2)` satisfy `(k) -> (dep)` yet are two `DISTINCT k, dep` rows and one `GROUP BY k` group. So the columns a rewrite keeps grouping by, and the selected columns that reach a key, are classified the same way as for [dropping `DISTINCT` over a key](rewrite-rules.md#distinct-over-a-declared-key): an exact declared type is used and listed; a column whose type does not say is used under the listed premise `<column> compares by exact value: binary collation, no FLOAT64 (assumed; its type does not say)`; `FLOAT64`, `INTERVAL` and `STRING COLLATE` with a non-binary collation decline the rewrite.

#### Wildcards in `simplify-fd`

`kumosql simplify-fd` (`kumosql_api::simplify_fd`, Python `simplify_fd`) expands `*`, `t.*`, and each with `EXCEPT (...)` and `REPLACE (expr AS col, ...)` to explicit columns before the analysis, so a `SELECT DISTINCT *` or a `t.*` next to a window can be simplified. The columns come from `--schema` (or the `schema` of `kumosql.yaml`), in the order the schema declares them. The expansion is the one `semantic-parity` uses (`kumosql_prover::wildcard`), and it also reaches subqueries and CTEs:

* a wildcard over a **declared table** takes the schema's columns;
* a wildcard over a **CTE** or a **derived table** takes the output columns of its `SELECT`, after that `SELECT` was expanded itself (an alias or a plain column reference names each output; an expression without an alias, `SELECT AS STRUCT` or a repeated name leaves the columns unknown);
* an unqualified `*` needs one source in `FROM`; with several, write `t.*` for each.

**What the output shows.** A `SELECT` that a rewrite changed is written out with the expanded column list. A `SELECT` that no rewrite changed keeps its text, wildcard included, so a query with nothing to simplify comes back as it went in. Every expansion that stays in the output adds an `assumptions` entry per table whose declared columns it read (`SELECT * over table orders stands for the columns the schema declares for it, in that order: ...`): the rewrite holds only if the schema lists every column of the table. The rewrite itself is verified the way it is without wildcards: each applied rewrite lists its premises.

**When a wildcard is not expanded** the query is left alone and `declined` names what is missing. A decline of this kind carries a `code` next to its `reason`: `missing_schema` for a table the schema does not declare (or declares without columns), a column an `EXCEPT` or `REPLACE` names that the source lacks, or a CTE or subquery whose own columns are not known (the reason names the table behind it); `unsupported_syntax` for `*` over several sources, a wildcard over `UNNEST`, a table function or `PIVOT`, a `FOR SYSTEM_TIME AS OF` read, or a subquery column without a name; `invalid_request` for a contradictory `EXCEPT`/`REPLACE` or a qualifier that names no source. Reasons name tables, CTEs, aliases and columns, never SQL text. Declines of other kinds have no `code`. Without a schema, a wildcard over a table is `missing_schema` for that table. A wildcard is only reported when the select has dependencies that could simplify it.

The library option is `SimplifyOptions::expand_wildcards`, off by default so existing library callers and proofs read stars as written; the API, the CLI and Python turn it on. Queries without a wildcard behave as before.


### Equivalence proofs

When the schema carries FDs, `prove_equivalent_smt` normalizes both sides through the same simplification before comparing them and lists the FDs as assumptions of a proven result. Counterexample search respects the declared FDs: it generates rows that satisfy them (unscoped ones) and discards any candidate database that violates one, so a "refutation" never relies on a database the FD excludes.

### Tie determinism

For a nested `LIMIT`, ordering by all projected names alone is insufficient. A key or a dependency must justify the selection because an outer query may observe which tied row was chosen.

`check_tie_determinism_with(sql, &TieFacts)` closes `PARTITION BY` and `ORDER BY` columns under the FDs (and keys, from the same schema).

* A window is deterministic if some unique key is in the closure, **or** every column the query reads is in the closure so tied rows are interchangeable. Independent positional windows can pair tied rows differently, so the second case requires a single positional window. It applies only when some read column needs a rule (a query that reads only the ordering columns is still reported, as before), not to aggregated selects, `SELECT *`, subqueries or projections with per-row volatile calls.
* `ANY_VALUE`, and order-free `ARRAY_AGG`/`STRING_AGG`, over columns determined by the group are deterministic; `ARRAY_AGG ... ORDER BY` works through the closure of order and group columns; `LIMIT` is deterministic when the ordering determines every output.

The fixture `fd-row-number-latest-row-per-key` (latest row per order) is the motivating case: without `order_id -> customer_id` the `ROW_NUMBER` subquery is flagged, with it the query is deterministic and equals `MAX(customer_id) ... GROUP BY order_id`.

## Premises and limits

* Every result lists the FD text (`(a) -> (b) in t (declared functional dependency)`, with its scope and matching) it rests on; an FD you did not declare, or that was not admitted, is never assumed.
* Scope matching is exact on canonical text, with no implication between filters.
* Nested joins, `USING` and `NATURAL` joins are opaque to the derivation.
* `FLOAT64` dependents are refused (equal values can differ in bits).
* The tie-determinism relaxation is not applied to aggregated selects, `SELECT *` or subqueries.
* Scoped FDs are enforced in counterexample search by filtering candidates, not by repairing rows; synthetic datasets used for execution do not honour FDs.
* The in-repo evaluator has no window functions, so tie cases are verified by the analysis plus an exhaustive model of every tie-break (see the integration tests), not by running them.
