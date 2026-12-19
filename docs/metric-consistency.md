# Metric consistency

Two output columns can carry the same name and different meanings: one counts refunds that were not fraud, the other counts all of them; one is computed over only the last 90 days; one joins a table that can repeat its rows. KumoSQL reads the SQL and states what each output column is, in one canonical form that two columns can be compared by. It reports what it read. It does not judge whether a difference matters.

Everything runs locally and offline. No SQL is executed.

## Metric definitions

```
kumosql metric-definition <project-dir> [--model MODEL [--column COLUMN]] [--assume-grain ...] [--schema FILE]
```

```rust
use kumosql_analysis::metrics::{metric_definition, MetricDefinitionOptions};

let def = metric_definition(&pipeline, "daily_refund_rate", "refund_rate_pct", &MetricDefinitionOptions::default());
```

The CLI prints `kumosql/metric-definition/v1` JSON (schema: `crates/kumosql-api/schemas/v1/metric-definition.schema.json`, also printed by `kumosql schema metric-definition`). The library exposes `metric_definition`, `model_metric_definitions` and `metric_definitions`; the last returns every column of every model sorted by model and column, independent of the order the models were loaded in. In Python, `kumosql.metric_definition(project_dir, model=None, column=None)`.

### What a definition holds

| Field | Meaning |
| --- | --- |
| `aggregate` | `sum`, `count`, `avg`, `min`, `max`, `any_value`, ... with a `distinct` flag. `{"other": "NAME"}` for a function not listed. `null` when the column is not aggregated here. |
| `measure` | What is aggregated, as normalized meaning text over source columns (`col:proj.raw.orders.amount`), or `*` for rows. Includes the source columns it reads. |
| `conditional` | The predicate inside the aggregate. `COUNTIF(p)`, `COUNT(IF(p, 1, NULL))`, `SUM(IF(p, 1, 0))`, `SUM(CASE WHEN p THEN 1 ELSE 0 END)` and `COUNT(CASE WHEN p THEN 1 END)` are one definition: a `count` of `*` conditional on `p`. |
| `ratio` | When the column is a division: the numerator and denominator, each a complete definition, and what happens when the denominator is zero (`error`, `null`, `zero`, `ieee_special`). `SAFE_DIVIDE(a, b)`, `a / NULLIF(b, 0)` and `IF(b = 0, NULL, a / b)` agree. |
| `scale` | `value = rounding(multiplier * core + offset)`, with exact rational constants as text (`"100"`, `"1/1000"`). `100 * a / b` and `a / b * 100` have the same scale. |
| `row_scope` | The conditions on the rows that reach the aggregate: `WHERE`, one-sided join `ON` conditions, the existence condition of inner joins, `HAVING` and `QUALIFY`, collected through upstream models and CTEs. In conjunctive normal form, sorted and without duplicates, written over source columns, so `status != 'x'` in a staging view and in the final query agree. Each entry names the model that wrote it and where. |
| `time_window` | The conjuncts of the row scope that constrain a `DATE`, `TIMESTAMP` or `DATETIME` column (by schema type, or by a clock or date constructor), split out so windows can be compared on their own. |
| `grain` | `table` (scalar aggregate), `{"keys": [...]}` (the `GROUP BY` keys or the model grain, as source meanings) or `{"unknown": reason}`. |
| `fanout_risk` | Joins whose other side has no proven unique key on the join columns, so the join can repeat rows before the aggregate. A key the project declares counts as proven. The reason is one of `no_proven_unique_key`, `join_columns_do_not_cover_key`, `join_can_multiply_rows`, `not_a_plain_join`. |
| `null_handling` | `COALESCE` inside the aggregate (`measure_default`) or around it (`result_default`); what the aggregate yields for a group with rows but none that match (`no_match_result`: `SUM(IF(p, x, 0))` is `zero`, `SUM(IF(p, x, NULL))` is `null`); and, at `table` grain only, what it yields over no rows (`empty_input_result`: `COUNT` is `zero`, `SUM` is `null`). |
| `passthrough_of` | For `SELECT x` copies of an upstream column, the column copied. A copy takes the upstream column's definition, so a renamed column compares equal to its source. |
| `location` | Project-relative file and 1-based line of the `SELECT` item, and of each predicate, measure and fan-out join. `null` when the text cannot be located unambiguously. |
| `unresolved` | Every part that could not be read, with a reason. |

### Comparing

`MetricDefinition` derives `PartialEq`. `without_locations()` clears source locations (in ratio sides too) so definitions of the same text in different files compare with `==`. `semantic_view()` also drops model and column names, `origin_model`, `passthrough_of` and the order of the row scope. `semantic_eq(&other)` compares semantic views and is `false` when either definition has anything unresolved or an unknown grain: what could not be read is never reported equal.

Differences the definition keeps apart on purpose: a `SUM` over a filtered scope and the same `SUM` with the filter inside an `IF` (different `row_scope`, different `grain` effects); `COUNT(x)` and `COUNT(*)`; `SUM(IF(p, 1, 0))` and `COUNTIF(p)` over an empty input at table grain; `SUM(CAST(p AS INT64))`, which is `NULL` for an all-`NULL` group and is therefore not folded into a count.

### Limits

- Sides of a ratio carry the row scope, grain and fan-out of the `SELECT` that computes them; an inline side repeats the ratio's own, and a side read from a CTE or model carries that source's.
- A `SUM` of an upstream `SUM` is not flattened: the outer aggregate is reported over the upstream column.
- `RIGHT` and `FULL` joins, window functions in measures, and expressions that cannot be normalized are listed in `unresolved` with a reason, not guessed.
- Row-scope predicates are normalized syntactically (case, quoting, operand order of comparisons, De Morgan, `BETWEEN`, absorption, at most 64 clauses). Two predicates that are equal only by arithmetic or data facts are reported as different, never as equal.
- A filter on `CURRENT_DATE()` or `CURRENT_TIMESTAMP()` is read as written. Its value is not evaluated.

## Logic diff

```
kumosql metric-diff <project-dir> --left MODEL.COLUMN --right MODEL.COLUMN [--format json|markdown] [--assume-grain ...] [--schema FILE]
```

```rust
use kumosql_analysis::metrics::{diff_metrics, metric_definition, render_markdown, MetricDefinitionOptions};

let options = MetricDefinitionOptions::default();
let a = metric_definition(&pipeline, "revenue_a", "revenue", &options);
let b = metric_definition(&pipeline, "revenue_b", "revenue", &options);
let diff = diff_metrics(&a, &b);          // or diff_metrics_with(&a, &b, &MetricDiffOptions { .. })
println!("{}", render_markdown(&diff));
```

Two definitions that are not equal still need explaining: which part differs, in the terms an analyst uses when reviewing two metrics side by side. `diff_metrics` compares two definitions part by part and lists typed differences, each with a severity, the fragment on both sides (with file and line), and one sentence. The CLI prints the `kumosql/metric-diff/v1` JSON document (schema: `crates/kumosql-api/schemas/v1/metric-diff.schema.json`, also printed by `kumosql schema metric-diff`) or, with `--format markdown`, a table for pull requests and reports. In Python, `kumosql.metric_diff(project_dir, left=..., right=...)` returns the JSON document.

```
| Kind | Severity | A | B | Explanation |
| --- | --- | --- | --- | --- |
| aggregate_function | high | `SUM(orders.amount)` (definitions/revenue_a.sqlx:8) in `revenue_a` | `AVG(orders.amount)` (definitions/revenue_b.sqlx:8) in `revenue_b` | A aggregates with `SUM`; B aggregates with `AVG`. |
| row_scope_missing | high | - | `orders.status != 'cancelled'` (definitions/revenue_b.sqlx:10) in `revenue_b` | B excludes rows unless `orders.status != 'cancelled'` (WHERE of `revenue_b`); A does not. |
| row_scope_conflict (subset) | high | `orders.status IN ('a', 'b')` (definitions/rate_a.sqlx:9) in `rate_a` | `orders.status != 'c'` (definitions/rate_b.sqlx:8) in `rate_b` | A keeps only rows where `orders.status IN ('a', 'b')` (WHERE of `rate_a`) but B has `orders.status != 'c'` (WHERE of `rate_b`); every row A keeps, B keeps too (A is stricter). |
```

### What the diff says

`equal_definitions` is **definitional** equality: no difference, and nothing unresolved on either side. It is not a proof that the two columns hold equal values. The data, the contents of upstream tables, and anything outside the definition are not compared. A definition with an unresolved part is never equal to anything, and an unresolved part is a difference of its own (`unresolved`, with its reason), never skipped.

The diff is minimal. A condition both sides require is not reported, and neither are forms of equal meaning: `COUNTIF(p)`, `SUM(IF(p, 1, 0))` and `COUNT(CASE WHEN p THEN 1 END)` are one definition already. Differences are listed in a fixed order: by kind (the order of the table below), then by fragment, so the JSON is byte-identical between runs, and swapping A and B swaps `row_scope_extra` with `row_scope_missing` and `subset` with `superset` and changes nothing else.

| Kind | Severity | What it reports |
| --- | --- | --- |
| `distinct_vs_rows` | high | `COUNT(DISTINCT order_id)` against `COUNT(*)` or `COUNT(order_id)`: the same function, one side aggregating distinct values. |
| `aggregate_function` | high (medium when one side is `ANY_VALUE` or an approximate function) | `SUM` against `AVG`, `MAX` against `ANY_VALUE`; also a ratio against a single aggregate, or an aggregate against a row-level value. |
| `measure_expression` | high | A different measured column or arithmetic. `*` (rows) against a column is this too, unless the sides differ in `DISTINCT`. Two expressions are the same only when their text is the same or the prover shows them equal in every row. |
| `row_scope_extra` / `row_scope_missing` | high | A condition on side A only / side B only: a `WHERE`, join, `HAVING` or `QUALIFY` condition, or the condition inside the aggregate (`COUNTIF(p)` against `COUNT(*)`). |
| `row_scope_conflict` | high | Two different conditions on the same source columns, with `relation`: `subset`, `superset`, `disjoint`, `overlapping` or `unknown`. |
| `ratio_numerator` / `ratio_denominator` | the highest severity inside | The numerators or denominators differ; `nested` holds the differences inside that part (they are compared like two definitions). A side that reads the rows of the whole ratio does not repeat the ratio's own row scope, grain or fan-out. |
| `zero_denominator` | medium | A zero denominator yields an error on one side and `NULL`, `0` or an IEEE value on the other. |
| `scale` | high; low for rounding alone | A different multiplier (`100 * a / b` against a fraction), offset or rounding. |
| `null_handling` | medium; low for `SUM(COALESCE(x, 0))` against `SUM(x)` | `COALESCE` inside the aggregate on one side only (it changes `AVG` and `COUNT(x)`), `COALESCE` around it, what a group with no matching row yields (`0` or `NULL`), and what a scalar aggregate over no rows yields. |
| `grain` | high when the key sets are incomparable, medium when one rolls up to the other | Different `GROUP BY` keys. `grain_rollup` is `left_finer`, `right_finer` or `incomparable`, by inclusion of the key sets (functional dependencies are not used); a scalar aggregate rolls up from any grouping. |
| `time_window` | high | Date or timestamp conditions that differ: two fixed windows, a rolling window against a calendar month, a clock against a constant. `relation` as for row-scope conflicts. |
| `fanout` | medium | A join that can repeat rows on one side only (or for different reasons). A stated risk, not a measured one. |
| `unresolved` | medium | A part that could not be read on either side, with its reason. |

Severity is a convention per kind, not a measurement of how far two values are apart.

### How conditions are compared

Conditions are compared by what they mean, with the prover's implication (`kumosql_prover::logic::implies`), never by text and never by the clause they were written in: the same condition in a `WHERE` and in an inner join's `ON` is one condition, and so are `x > 5` and `5 < x`, `x IN (1, 2)` and `x = 1 OR x = 2`, or a conjunction in another order. The clause and the model that wrote a condition are reported as context (`clause`, `origin_model`).

1. The row scope and the time window of a side are its conjuncts. A conjunct of A is *covered* when B's whole scope (all its conjuncts together) is proven to imply it, and the same the other way round. A covered conjunct is never reported.
2. An uncovered conjunct is paired with a conjunct of the other side that reads some of the same source columns and is uncovered too, or is *implied only* (covered, with no equivalent on its own side: `status != 'c'` next to `status IN ('a', 'b')`). Pairs are chosen greedily, both-uncovered first, in an order that does not depend on which side is A. A pair is a `row_scope_conflict` (a `time_window` difference when either is a date or timestamp condition) and its `relation` comes from the implication in both directions and from disjointness.
3. An uncovered conjunct with no partner is `row_scope_extra` (A) or `row_scope_missing` (B), or a one-sided `time_window`.

Only a proof counts as "covered" or "equivalent". `subset` means A's condition is proven to imply B's and the converse is not proven (so A is stricter or equal); `disjoint` means no row satisfies both; `overlapping` means neither implication was proven and the prover found a candidate row satisfying both (a candidate, not a proof); anything the prover cannot decide, or that cannot be read as a condition, is `unknown` and is reported as a difference, never as equal. The prover declines to refute comparisons of strings, so two different string conditions are typically `unknown` unless one implies the other (`status IN ('a', 'b')` and `status != 'c'` are decided, for lowercase words). `MetricDiffOptions` states what the prover may assume about source columns (`not_null`, `integer`, `exact`, as `col:proj.dataset.table.column` or without the prefix); the default assumes nothing.

### Limits

- The comparison is of definitions. Arithmetic is compared as written unless the prover can show two expressions equal (`a + b` and `b + a` are reported as different measures).
- A condition of a model is located by its text; a text that occurs twice in a file, or not at all, has no `location` rather than a wrong one. Aggregate-level parts (aggregate function, scale, null handling, grain) name the line of the column's `SELECT` item.
- What an aggregate yields for a group with no matching row, and over an empty input, follow from the function and the condition: they are compared only when the functions agree and both or neither side has a condition inside the aggregate, so a difference is not reported twice.
- A ratio is compared with a ratio part by part; a ratio against a single aggregate is one `aggregate_function` difference (`AVG(x)` is not read as `SUM(x) / COUNT(x)`).

## Prove, counterexample and gap SQL

`kumosql metric-proof <project> --left MODEL.COLUMN --right MODEL.COLUMN [--top N] [--tolerance abs:V|rel:V|V] [--snapshot TIMESTAMP]` (`kumosql_refactor::metric_proof::prove_metric_pair`, schema `kumosql/metric-proof/v1`) asks whether two output columns hold the same metric, and answers with one of three verdicts. Everything runs locally; **no SQL is executed**. The SQL the document carries is for you to read and, if you choose, run in your own project.

| `verdict.status` | Means | Does not mean |
|---|---|---|
| `equivalent` | The prover proved that the two metrics return the same rows at the shared grain **under the listed `facts` and `assumptions`**. | That the facts hold in your data (assertions are checked when they run, BigQuery does not enforce keys), or that the definitions are written alike. |
| `different` | A counterexample is in `counterexample`: source rows within the declared constraints (keys, `NOT NULL`, accepted values) on which both metric queries were evaluated and returned different values. | That the difference is large in your data; use `gap_sql` for that. |
| `unknown` | The pair is not proven equal and no counterexample was found. `verdict.reason` is a typed reason (a missing rule, a missing declaration, an unsupported construct, a size limit) with the smallest input that would settle it. | **Equal.** Unknown is never reported as equal. |

### What is compared

1. **Grain.** The two models' grain keys are matched by meaning (the source column each key resolves to). `grain.relation` is `same`, `left_rolls_up_to_right` or `right_rolls_up_to_left`, or `not_comparable` with a typed `kind` (`unresolved_definition`, `key_not_in_output`, `incomparable_keys`, `not_additive`). A finer side is rolled up to the coarser keys only when its value is additive: a plain `SUM`, `COUNT`, `MIN` or `MAX` with no `DISTINCT`, offset or rounding. An `AVG`, a `COUNT(DISTINCT ...)`, a ratio or a rounded value is `not_additive` and nothing is compared.
2. **Proof.** Each model is inlined into a query over its source tables and the pair goes to the prover with the facts the project declares for **source tables** (schema types, `NOT NULL`, unique keys, accepted values from Dataform assertions). `facts` lists the declared premises the proof used, with the `file` of the assertion each comes from; `assumptions` lists every premise the prover states, including its modeling assumptions (for example that runtime errors are not modeled). `facts` that belong to a model rather than a source table are not used.
3. **Counterexample.** When there is no proof, a bounded search looks for source rows on which the two queries differ. A row set is reported only after both queries were evaluated on exactly those rows and the declared constraints were checked in them. The search draws values from the queries' literals and from the accepted values of declared row conditions; it is not exhaustive, so finding none leaves the verdict `unknown` and says why that settles nothing (`verdict.no_counterexample`).
4. **Vacuous differences.** A difference of the diff is listed in `vacuous` only when project facts prove it changes nothing: an extra or missing row condition that holds for every row (`status != 'cancelled'` next to an accepted-values assertion of `paid` and `refunded` on a `NOT NULL` column), or a `COALESCE` default on a measure that is `NOT NULL`. Each entry names the facts used. A vacuous difference does not by itself make the verdict `equivalent`; the verdict is the prover's.

### SQL that is generated

All SQL is checked with `validate_readonly_query` before it is returned, and is never executed by KumoSQL.

- **`gap_sql.summary`** sizes the gap over the real model tables: keys compared, keys on one side only, keys that differ, their share, and the largest and total absolute difference. **`gap_sql.top_keys`** lists the `--top` keys (default 10) with both values and the absolute and relative difference. Keys are joined with a `FULL OUTER JOIN`; a `NULL` key equals a `NULL` key. `--tolerance` makes values within the bound count as equal (numeric values only); `--snapshot` reads both tables `FOR SYSTEM_TIME AS OF` one timestamp.
- **`attribution`** has one entry for each difference that can be turned off alone: a row condition one side lacks (`row_scope_extra`, `row_scope_missing`, `row_scope_conflict`), `distinct_vs_rows`, `null_handling` and `scale`. Its `sql` returns two rows, the unchanged comparison (`baseline`) and the comparison after that single difference is turned off on one side, so the drop in `keys_that_differ` and in the absolute gap is the share of the gap that difference explains. Both sides are rebuilt from their definitions over the one source table they read. A metric that is a ratio, reads more than one table, has parts that could not be read or has a grain or condition that is not over plain source columns gets a typed `blocked` reason instead of SQL.

### Limits

- A model that cannot be inlined (an incremental model, an unresolved template, a nondeterministic function) gets `unknown` with that as the typed reason.
- The prover has no rule that relates `COUNTIF(p)` to `SUM(IF(p, 1, 0))`, or `COUNT(*)` to `COUNT(DISTINCT id)` under a unique key; such pairs are `unknown`, never `different`, and never `equivalent`.
- The counterexample search is bounded (`SearchConfig`: trials and rows per table); a `different` is always a verified one, an `unknown` is open.
- The proof covers the values the two metric queries return at the shared grain. It does not model runtime errors, and it says nothing about the real data beyond the facts it lists.
