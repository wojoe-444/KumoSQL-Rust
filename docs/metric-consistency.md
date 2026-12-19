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
