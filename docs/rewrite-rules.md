# SQL proofs and rewrites

Use `kumosql::prover::prove_equivalent` for a direct equivalence check and `ProveOptions` for proof limits, optional extended syntax, and declared schema facts. Inspect the returned status and evidence. A conditional proof is valid only under its stated conditions.

`kumosql::prover::smt::prove_equivalent_smt` exposes the constraint-based prover and accepts a timeout and exact-arithmetic options. The optional Z3 and SQLSolver interfaces are under `kumosql::prover::z3` and `kumosql::prover::sqlsolver`. On the command line, `kumosql prove-backend --backend NAME` asks one of them; see [comparing and simplifying queries](cli.md#comparing-and-simplifying-queries).

## When a join can disappear

See [comparison guarantees](comparison-guarantees.md) for the Rust API, calling examples and resolution boundary.

Consider removing the join from this query while preserving every copy of each order.

```sql
SELECT o.id FROM orders o LEFT JOIN customers c ON o.customer_id = c.id
```

- **At most one match.** If both columns are declared `INT64` and `customers.id` is unique, each order produces exactly one output row. A missing match or NULL probe produces a padded row. Extra filters in `ON` can only reduce matches. For a composite key, equality must pin every component. A grouped or distinct derived table needs the same comparison check before an inner join can become `EXISTS`.
- **At least one match.** Converting LEFT to INNER needs a preserved child with non-NULL foreign-key columns and an exact match between the foreign key and the full `ON` predicate. An additional filter can exclude the referenced row. Duplicate parents are fine for this conversion because both joins keep every match.
- **Exactly one match.** Removing an unused INNER join needs both guarantees. A nullable child can disappear and two matching parents can duplicate an order.

The prover checks resolved column operands before simplifying expressions. It accepts matching declared base types among `INT64`, `NUMERIC`, `BIGNUMERIC`, `BOOL`, `DATE`, `DATETIME`, `TIME` and `TIMESTAMP`, including recognized aliases. Supply both types with `TableSchema::with_types`. Conditional retries can supply missing keys and nullability but cannot supply comparison semantics. These schema-assisted proofs depend on the declarations holding in the data.

The check declines computed operands, casts, mixed or missing types, NULL-safe comparisons, floats and strings. The schema cannot distinguish column collations. For example, `COLLATE(o.customer_id, 'und:ci') = c.id` can match both `ABC` and `abc` despite ordinary string uniqueness. A FLOAT64 probe at 2^53 can match distinct INT64 keys 9007199254740992 and 9007199254740993. Even a constant-true `IF` choosing an integer column can promote it to FLOAT64 through the unused branch. A refusal alone supplies no counterexample.

The guard looks up two declared types per candidate equality. Matching a composite foreign key of width k uses O(k) temporary references and at most O(k²) pair comparisons per candidate key. It reads no table data. Run `cargo test --offline -p kumosql-prover --test join_comparisons` for the offline boundary cases.

## DISTINCT over a declared key

`SELECT DISTINCT k, v FROM t` equals `SELECT k, v FROM t` when `k` is a unique key of `t`: no two rows are equal. But `DISTINCT` compares `k` the way `GROUP BY` does, under the column's collation and float classes, while a key is about values. Under a case-insensitive collation `'A'` and `'a'` are two key values and one `DISTINCT` row; `0.0` and `-0.0` are one `FLOAT64` group. So each key column is classified by its declared type (`kumosql::prover::key_comparison`):

| Key column | Result | Recorded premise |
| --- | --- | --- |
| `INT64`, `NUMERIC`, `BIGNUMERIC`, `BOOL`, `BYTES`, `DATE`, `DATETIME`, `TIME`, `TIMESTAMP` | `DISTINCT` dropped | `t.k holds INT64 values (declared type)` |
| `STRING` with no collation, or a binary one (`STRING COLLATE ''`) | `DISTINCT` dropped | `t.k holds STRING values compared by binary collation (declared type; no other collation declared)` |
| no declared type, or one not classified (`JSON`, `STRUCT<...>`) | `DISTINCT` dropped under a disclosed premise | `t.k compares by exact value: binary collation, no FLOAT64 (assumed; its type does not say)` |
| `FLOAT64`, `INTERVAL`, `STRING COLLATE 'und:ci'` (any non-binary collation) | `DISTINCT` kept | none |

A collation is declared in the type, as DDL writes it: `TableSchema::with_types([("k", "STRING COLLATE 'und:ci'")])`. BigQuery table metadata (`ProverSchema::add_bigquery_table`) carries a field's `collation`, or the table's `defaultCollation`, into the type. Other sources of column types (for example `INFORMATION_SCHEMA.COLUMNS.data_type`) do not carry the collation, so a `STRING` key read from them is taken as binary, and the premise says so.

The exact-value premise is an ordinary listed assumption. `kumosql_prover::admission` does not recognize it, so a proof that consumes it is `conditional` and is never applied automatically, even when the declared facts are authorized: model reuse, for example, reports such a replacement as `proven_with_assumptions`. Declare the key's type to remove the premise. The rule is modeled in [DistinctKeyProof.lean](../experiments/sql-foundations/behavior/DistinctKeyProof.lean): exact types are sound unconditionally, an untyped key is sound under the premise and needs it, and each refused type has a counterexample. The [functional-dependency rewrites](functional-dependencies.md) classify the columns they group by the same way.

## Array expansion and membership

The prover treats each explicit `UNNEST` as an expansion of its input row. It keeps duplicates, binds the array before introducing the element and optional offset, and preserves the order of lateral sources. For example, these queries return the same bag.

```sql
SELECT o.id, x AS tag, i AS pos FROM orders o, UNNEST(o.tags) x WITH OFFSET i
SELECT a.id, y AS tag, offset AS pos FROM orders a CROSS JOIN UNNEST(a.tags) y WITH OFFSET
```

An empty array produces no inner rows. A left join with no match supplies NULL for both the element and offset. An offset can expose an unstable order from `ARRAY(SELECT ...)`. Use explicit projections when the element layout is unknown. The canonicalizer declines ambiguous bindings, modified stars over expansions, and expansions mixed with `USING`, parenthesized joins, `RIGHT` or `FULL` joins.

A positive `WHERE` conjunct such as `3 IN UNNEST(items)` keeps the same rows as `EXISTS (SELECT 1 FROM UNNEST(items) x WHERE x = 3)`. In a projection or under negation, a NULL element can make membership NULL while the existence test returns FALSE. The prover keeps those forms distinct.

## Why a refactor stays unproven

An unproven result carries its reason. The following checks can help explain it.

- **No schema.** Without declared columns the prover cannot tell which table owns a `USING` column when several tables precede the join, or whether a `GROUP BY` name is a select alias or a column. Declare the tables with `ProverSchema` and `TableSchema` (columns, and unique keys where they hold) and pass it with `ProveOptions::with_schema`.
- **Tie-dependent results.** `ROW_NUMBER`, `LAG`, `FIRST_VALUE` and other positional windows can change when ties break differently. The prover checks whether the partition and ordering together cover a unique key. It follows projected keys through CTEs and subqueries, including grouping columns, a complete `DISTINCT` row and the partition columns left by `QUALIFY ROW_NUMBER() OVER (...) = 1`. A global aggregate such as `SELECT COUNT(*) FROM t` produces at most one row. A key created by `QUALIFY` only helps later queries. The window choosing the survivor still needs its own tie check.
- **SQLX keys.** For a single model query, literal `assertions.uniqueKey`, `assertions.uniqueKeys` and top-level `uniqueKey` can supply a window key when each key column passes through the final projection unchanged, possibly renamed, and no `QUALIFY`, `DISTINCT` or `LIMIT` removes rows after the window. Proofs list the assumption that the output key is unique even for nulls. The incremental merge key is unchecked. These claims never declare a key on an upstream table.
- **Coordinating ties.** `ProveOptions::same_tie_breaking` is off by default. Set it to prove a pair that computes a tie-dependent result from the same rows on the assumption that tied rows break the same way in both queries. This also applies to `ANY_VALUE`, `ARRAY_AGG` without a deciding `ORDER BY` and `LIMIT` inside a subquery. Each such proof lists the assumption and the site it covers. Volatile calls (`RAND`, sampling, approximate aggregates) are never covered.
- **Unsupported constructs.** The prover declines queries with `NATURAL JOIN` or nonliteral `PIVOT` buckets even when the rewrite leaves them unchanged.

`SELECT * REPLACE` and `FULL JOIN ... USING` are normalized. A name replaced by `REPLACE` that is then read by `GROUP BY`, `HAVING`, `QUALIFY` or `ORDER BY` is not proven.

Use `kumosql::rewrite::apply_rule` for one rule or `apply_rules` for a sequence. The result contains the resulting SQL and the verification of each step. Check `success()` before accepting the output. Use [`apply_rules_incremental`](#rewrite-with-declared-inputs-and-per-rule-verification) to keep the steps that prove and list the ones that do not. Use `check_idempotence` to test that a second application leaves the result unchanged.

## Rewriting to a fixed point

`apply_rules(&canonical_rule_order(), sql)` repeats the built-in cleanup sequence until every step reports zero changes and returns identical text. For example, removing a redundant `DISTINCT` can make two CTEs eligible for deduplication on the next pass. The result includes verification for every productive pass. If the sequence fails to settle within 16 passes, the pipeline reports a failure and returns the input. Other rule lists run once in the supplied order.

Statement edits preserve the order and number of comments, including comments in deleted CTEs. The splicer matches commented fragments between SQL keywords before aligning individual tokens. For example, a comment after a unique `SELECT` list stays with that list when inlining removes its trailing comma. If fragments repeat, disappear or change order, a comment may move to a nearby token boundary or to the start of the statement.

In SQLX, removing an unused CTE also removes its literal table references. Identical references can be merged or repeated. Dynamic expressions and placeholders for whole clauses still require exactly one occurrence, and ordinary `restore_sqlx` remains strict.

## Unused CTE columns

`prune_unused_cte_columns` (in the canonical order of `rewrite`, and among the simpler forms `minimize` tries) drops the columns a CTE computes that no reader names. `WITH r AS (SELECT a, b, c FROM t) SELECT a, b FROM r` loses `c`, and a chain `r1` -> `r2` -> final query loses it in every layer. The result is proved like any other rewrite.

A CTE is left as written when it is recursive, is not a plain `SELECT` (a set operation reads by position), has `DISTINCT`, `SELECT AS`, `GROUP BY ALL`, `*` or duplicate names, or when a reader takes columns without naming them (`*`, `r.*`, `* EXCEPT`, `NATURAL JOIN`, a whole-row value such as `COUNT(r)`). A column stays when the CTE's own `GROUP BY`, `HAVING`, `QUALIFY`, window or `ORDER BY` names it, when an `UNNEST` in it multiplies rows, or when it is the aggregate that makes a query without `GROUP BY` return one row. Ordinals are renumbered.

Dropping an expression that can fail (`b / 0`, `SUM(b)`) is proved only for inputs on which the original succeeds, so it needs `--admit universal`.

## Rewrite with declared inputs and per-rule verification

`kumosql rewrite` (`kumosql_api::rewrite_with`, `kumosql.rewrite` in Python, the `rewrite_query` MCP tool) verifies each rule on its own instead of the whole sequence at once. The library entry point is `kumosql::rewrite::apply_rules_incremental`.

1. Rules run in their existing deterministic order. After each rule, the new text is verified against the last proven text.
2. A step that is proven is kept and becomes the new last proven text. A step that is not proven (`unproven`, `refuted` or `failed`) is skipped: the text stays at the last proven state, the rule is recorded in `skipped_rules` with its status and a typed `unknown_reason`, and the run continues with the next rule.
3. The final `sql` is the composition of the proven steps only. `applied_rules` lists the rules that changed the text; `skipped_rules` lists each rule that was not kept (`rule`, `pass`, `status`, `reason`, `unknown_reason`). Both lists are deterministic. A reason holds codes and names, never SQL text, literals or paths.
4. A run with kept steps and skipped rules has status `proven`, because the returned `sql` is proven; the skipped rules explain what was left out. If nothing is kept and a rule was skipped, the verification is the one of the first skipped rule, its `unknown_reason` prefixed with `rule NAME:`, and `sql` is the input.

A skipped rule is not tried again until the text it reads changes. The canonical order repeats its passes until nothing changes, as before; an explicit rule list runs once.

**Work bound.** One run applies at most 16 passes x the number of rules (`MAX_PASSES`; an explicit list is one pass). Each application runs the prover once per statement it changed, under the same budget and timeout as before, so the total work is bounded by that product.

### Unadmitted rewrites and `--admit`

`--admit universal,execution,data` (the categories of `minimize --admit`; `user` is refused) lets a kept step rest on those assumptions, which are then listed in `assumptions`: `universal` accepts a proof that covers only inputs on which both queries succeed, `data` the declared facts of `--schema`, and `execution` the execution assumptions such as `stable_query` and float aggregation order.

A change that was found but is not admitted is never part of `sql`. It is reported under `unadmitted`:

- `sql`: the input with every rule step applied that the prover did not refute. **It is not proven output.**
- `status`: `not_admitted` (each step has a proof that rests on premises you did not admit) or `unproven` (some step has no proof).
- `missing_premises`: each premise with the `admit` category that grants it, or `null` when none does.
- `admit`: the categories that, added to yours, make this exact `sql` the proven output. Empty when none does.
- `check_sql`: a read-only BigQuery query that returns no rows when `sql` returns the same rows as the input. It tests the current data only, and a query with a volatile call or tied rows can differ between its two runs. KumoSQL never runs it.
- `tie_check_sql`: for each tie-dependent window of the input, a query counting the tied groups (`tied_groups`, 0 when the window ordering leaves no tie). `--same-tie-breaking`, or `--admit execution`, assumes tied rows are broken alike.

`skipped_rules` still holds codes and names only; the SQL of an unadmitted change is under `unadmitted`.

### Inputs

An `unknown_reason` that asks for a schema, key or fact can be answered with:

- `--schema FILE` (Python `schema=` / `schema_text=`): the table schema, in the format of `prove --schema`. Without the flag, the `schema` of `kumosql.yaml` applies, as for the other commands. The schema supplies column names and types, which let the prover resolve `USING` columns and star expansion.
- `--facts FILE` (Python `facts=`): table facts, `{"table": {"unique_keys": [...], "not_null": [...], "not_nan": [...], "functional_dependencies": [...]}}`, the format of `ties --facts`.
- `--contracts FILE` (Python `contracts=`): a contracts manifest or saved facts report, as for `prove --contracts`.

Facts and contracts are the caller's statement that the declared keys hold, so supplying either authorizes the proofs that rest on them. Each such proof lists its premises in the top-level `assumptions` of the output. A schema alone authorizes nothing, so it cannot make a proof depend on an unverified key. Rules that are skipped because a query can fail at run time (the error-scope premise) are not changed by these inputs.

## Filters on grouping keys

A shared pre-aggregated relation is usually read with a filter on one of its grouping columns. The prover normalizes two shapes so such a read proves equal to filtering first (rules R-REL-18 to R-REL-20 in the [rule audit](prover-rule-audit.md#14-update-filters-on-grouping-keys-563)):

```sql
SELECT k1, SUM(v) AS s FROM t WHERE k2 = 'X' GROUP BY k1;

SELECT k1, s FROM (SELECT k1, k2, SUM(v) AS s FROM t GROUP BY k1, k2) WHERE k2 = 'X';
```

1. **Filter below the grouping (R-REL-18).** A conjunct of the reading query's `WHERE` that reads only grouping-key columns of the derived table moves into the derived table's `WHERE`, rewritten over the key expressions.
2. **Pinned key dropped (R-REL-19).** A key fixed by `WHERE key = <literal>` leaves the `GROUP BY` when nothing reads it outside an aggregate.
3. **Pruned pinned key (R-REL-20).** A pinned key column the reading query never names leaves the derived table's output, so rule 2 can fire. The two examples above normalize to the same query.

The rules refuse, and the pair stays unproven, when:

- the conjunct reads an aggregate, a non-key output, a column of an enclosing query, or holds a subquery, a window or a non-deterministic call;
- the grouping is `ROLLUP`, `CUBE`, `GROUPING SETS` or `GROUP BY ALL`, or the derived table has `DISTINCT`, a window, `QUALIFY`, `ORDER BY` or `LIMIT`;
- a key compares by anything but value identity: `FLOAT64` (`0.0` and `-0.0` are one group with two observable values), a non-binary collation, or an expression whose type is not known to be exact. A declared exact type records its premise; an undeclared column records the exact-value premise and the proof stays conditional, as for `DISTINCT` above;
- the pin is anything but a top-level `key = literal` (`IS NULL`, `IN`, `OR`, a call such as `RAND()` or `CURRENT_DATE()`, a `NULL`, a literal of another kind than the declared type);
- the pin would remove the only grouping key. `GROUP BY k` over no rows returns no row, while grouping by nothing returns one, so `SELECT SUM(v) FROM t WHERE k = 'X' GROUP BY k` is not `SELECT SUM(v) FROM t WHERE k = 'X'`.

A filter that keeps several values of a key which is then projected away (`k2 IN ('X', 'Y')`) is not equal to grouping by the remaining keys; the counterexample search finds a database that separates the two. As for every canonical rule, runtime errors are not modeled: moving a filter below an aggregate can skip an overflow in a discarded group.
