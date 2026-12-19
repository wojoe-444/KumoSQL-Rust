# Cube planning

`kumosql cube-plan` (and `kumosql.cube_plan` in Python, `kumosql_analysis::cube_plan` in Rust) plans shared intermediate cubes for a set of aggregate outputs over fact and dimension tables. Computed one by one, every output scans the fact table and repeats the same joins. The planner proposes intermediates at a finer common grain, proves which outputs can be rolled up from which cube, and picks the set with the lowest total cost under a simple cost model you can override.

Everything runs locally and offline. Nothing is run against a warehouse: the document carries SQL sketches and says `"executed": false`. Refusal reasons and errors name tables, columns, measures, cube ids and field positions, never filter values. The SQL sketches do contain the request's filter literals.

## Request

```json
{
  "request": "kumosql/cube-plan-request/v1",
  "tables": [
    {"name": "sales", "rows": 1000000, "distinct": {"store_id": 500, "channel": 3}},
    {"name": "stores", "rows": 500, "key": ["store_id"], "distinct": {"region": 5, "subregion": 25}}
  ],
  "outputs": [
    {
      "id": "net_sales_by_subregion",
      "fact": "sales",
      "joins": [{"dim": "stores", "on": [{"fact": "store_id", "dim": "store_id"}]}],
      "group_by": ["stores.region", "stores.subregion"],
      "measures": [{"name": "net_sales", "agg": "sum", "column": "sales.amount"}]
    },
    {
      "id": "net_sales_by_region",
      "fact": "sales",
      "joins": [{"dim": "stores", "on": [{"fact": "store_id", "dim": "store_id"}]}],
      "group_by": ["stores.region"],
      "measures": [{"name": "net_sales", "agg": "sum", "column": "sales.amount"}]
    }
  ]
}
```

A complete example is [`examples/cube-plan-request.json`](examples/cube-plan-request.json); the request schema is [`requests/cube-plan.schema.json`](../crates/kumosql-api/schemas/v1/requests/cube-plan.schema.json).

- **`outputs`**, **`pinned`**, **`existing`**: cube specs. Each has an `id` (and optionally the `table` it is materialized as, default the id), one `fact` table, `joins` to dimensions, `group_by` columns, row `filters`, `measures` and an optional `rows` estimate. Columns are `TABLE.COLUMN`, the table being the fact table or a joined dimension.
- **Joins**: `{"dim", "on": [{"fact", "dim"}], "kind": "inner" | "left", "every_row_matches"}`. `every_row_matches` declares that every fact row finds a dimension row.
- **Filters**: `{"column", "op", "value", "selectivity"}` with `op` one of `=`, `!=`, `<`, `<=`, `>`, `>=`, `in`, `not_in` (an array value), `is_null`, `is_not_null` (no value). Filters are compared literally: two filters are the same when column, operator and value are.
- **Measures**: `{"name", "agg", "column", "filters"}` with `agg` one of `sum`, `count` (no column for `COUNT(*)`), `min`, `max`, `avg`, `count_distinct`. Measure `filters` act like `AGG(...) FILTER (WHERE ...)`.
- **`pinned`** cubes are built whatever they cost; the rest of the plan is chosen around them and may read them. **`existing`** cubes are already materialized: free to read, never rebuilt.
- **`tables`**: `rows`, `key` (columns unique together) and `distinct` counts per column, all optional.
- **`cost`**: overrides of the cost model below.
- **`sketch_precision`**: the precision (10 to 24, default 15) of the `HLL_COUNT` sketches offered for distinct counts; see [distinct counts](#distinct-counts).

## Roll-up rules

A target (an output, a pinned cube or a shared cube) is computed from a source cube when all of these hold; otherwise the plan lists the first rule that failed in `refusals`.

1. Both read the same fact table.
2. Every row filter of the source is also a row filter of the target. The target's other row filters must read columns in the source's grain (or of a dimension joined back).
3. Every join of the source appears unchanged in the target, or keeps every fact row exactly once: a `left` join, or an `inner` join with `every_row_matches`, on the dimension's declared `key`.
4. Every join of the target appears unchanged in the source, or the source keeps the fact-side join columns in its grain so the dimension can be joined back (a *late join*).
5. Every group-by column of the target is in the source's grain or comes from a late join. With `NET_SALES` by `(region, subregion)` materialized, `NET_SALES` by `region` is `SUM(net_sales) ... GROUP BY region` over it.
6. Every measure decomposes:
   - `SUM`, `COUNT`, `MIN`, `MAX` from the same aggregate of the same column (`COUNT(*)` from `COUNT(*)`), re-aggregated (`COUNT` by `SUM`).
   - `AVG` from a `SUM` and a `COUNT` of the same column: `SUM(s) / NULLIF(SUM(c), 0)`. `COUNT(*)` does not serve, since it counts `NULL`s.
   - `COUNT DISTINCT` only when the counted column is in the source's grain (or joined back).
   - A source measure whose measure filters are a subset of the target's is narrowed with `CASE WHEN`, which needs the remaining filter columns in the source's grain.
   - `MIN` and `MAX` of a grain column read it directly.
   - At exactly the same grain and row filters, a measure with the same definition (an `AVG`, a `COUNT DISTINCT`) is copied.

Floating-point `SUM` and `AVG` re-aggregated in a different order can differ in the last digits.

## Distinct counts

A distinct count cannot be pre-aggregated by summing, so every `count_distinct` measure of an output gets a `distinct_options` entry with two ways to share it. Both are sized with the cost model, each built at the output's own grain (a plan that shares a finer cube between outputs may need fewer rows).

**Distinct-key bridge (exact).** A cube that keeps the counted key (and the columns of the measure's filters) in its grain, so it has at most grain x key rows. The output counts distinct keys over the rolled-up cube. It is offered only when the roll-up is proven by the same rules as every other roll-up (the proof is `check_rollup`'s, and its SQL is in `proof.sql`); otherwise `status` is `refused` with a typed `refusal.code`.

- `COUNT(DISTINCT IF(c, k, NULL))` (a measure filter) needs the filter columns in the bridge grain, or the condition provably evaluable from grain columns or a joined-back dimension. A bridge cube without them is refused with `distinct_condition_not_in_grain`, one without the key with `distinct_key_not_in_grain`. The same codes appear on the `refusals` entries when a pinned or existing cube cannot serve a distinct count.
- `NULL` keys: `COUNT(DISTINCT k)` ignores them, and the roll-up does too. A `NULL` key is one extra group row of the bridge and is never counted.
- `estimated_rows` is the bridge's rows, `rows_without_key` the same cube without the key and `extra_rows` the difference. The estimate uses the declared (or `--stats`) distinct counts; `missing_inputs` lists the row and distinct counts that fell back to the default, so you know which input would settle the figure. `build_cost`, `consumer_cost` and `direct_cost` are the model's costs of building the bridge, computing the output from it and computing the output from the base tables.

**Sketch (approximate).** A cube at the output's grain holding `HLL_COUNT.INIT(key, precision)`, merged by consumers with `HLL_COUNT.MERGE` at the same or any coarser grain (a measure filter goes inside the sketch). It is always labeled approximate: `approximate: true`, `equivalent: false`, `admitted: false`. No proof is attempted, there is no `proof` field, and the planner never reads a sketch as the source of any roll-up or output, so a sketch can never be an equivalence or an admitted rewrite. `HLL_COUNT.INIT` takes `INT64`, `NUMERIC`, `BIGNUMERIC`, `STRING` or `BYTES` keys; the planner does not know column types, so check the key's type.

The error figures are HyperLogLog++'s asymptotic relative standard error `1.04 / sqrt(2^precision)` (`relative_standard_error`) and `1.96` times it (`relative_error_95`, about 95% of estimates). At the BigQuery default precision of 15 (32768 registers) that is about 0.57% (1.1% at 95%). They are statistical estimates, not guaranteed bounds, and merging sketches does not reduce the error. Precision is configurable with `sketch_precision`; each step up doubles the registers (and the sketch size) and divides the error by about 1.41.

The options are computed from the request's outputs without join shortcuts.

## Candidates and search

Shared candidates are proposed per fact table: one cube serving every output (with dimensions joined inside, and a *narrow* variant keyed by the fact-side join columns with dimensions joined back later), one per group of outputs with the same row filters, one per pair of outputs (up to 24 per fact table), and every step of an agglomerative merge that joins the two clusters with the smallest merged cube. A merged cube keeps the row filters all its members share, groups by the union of what its members need (group-by columns, columns of the filters they do not share, counted distinct columns) and holds the union of decomposed measures (`AVG` as `SUM` and `COUNT`).

Candidates no two cubes can be computed from are dropped. With at most 14 left, every subset is evaluated (`"search": "exhaustive"`); otherwise a deterministic greedy add, drop and swap search runs over the 64 with the most potential savings (`"search": "greedy"`). Given the chosen set, each cube's cheapest source is exact: cubes are built largest first, each from the base tables, an existing cube or a cube built before it. Outputs can be rolled up from other outputs. Shared cubes nothing reads are dropped.

## Cost model

| Field | Default | Meaning |
| --- | --- | --- |
| `scan_row` | 1 | Cost of reading one row |
| `join_row` | 1 | Cost per input row and per dimension row of one join |
| `write_row` | 1 | Cost of writing one row of a pinned or shared cube |
| `materialize_fixed` | 0 | Fixed cost of each pinned or shared cube |
| `default_rows` | 1000000 | Rows of a table that declares none |
| `default_distinct` | 100 | Distinct values of a column that declares none |
| `default_selectivity` | 1 | Fraction of rows a filter keeps when it declares none |

Building from a table or cube of `R` rows costs `scan_row * R`, plus `join_row * (R + D)` per join of a dimension with `D` rows. Pinned and shared cubes add `write_row * rows + materialize_fixed`. Outputs are written in every plan, so their write is not counted. A cube's rows are its `rows` when given; otherwise the fact rows times its filters' selectivities, capped by the product of its grain columns' distinct counts. Dimension columns determined by a joined key (in the grain) count once.

`naive_cost` computes every output from its base tables. `planned_cost` includes pinned cubes, reported apart as `pinned_cost`; `savings` is the difference.

**Rows and bytes from statistics.** With `--stats` (a `bq show --format=json`, `INFORMATION_SCHEMA` or key-profile export), a table that declares no `rows` takes its row count from the export and a column with no declared `distinct` takes its `APPROX_COUNT_DISTINCT` profile; a declared figure is never overwritten, and `stats_applied` lists what was filled in. The abstract costs above are unchanged. The same flags add `cost_estimate`: bytes, slot time and money of the plan against the naive plan, each with its source or the input it lacks, with literal date filters on a fact table pruned against partition-level statistics. See [cost estimates](cost-estimates.md).

## Output

`kumosql/cube-plan/v1` ([schema](../crates/kumosql-api/schemas/v1/cube-plan.schema.json)):

- `intermediates`: pinned and chosen shared cubes in build order, each with its spec (`group_by`, `joins`, `filters`, `measures`), `estimated_rows`, `source` (`base` or a cube id), `late_joins`, `cost`, build `sql` and what it `serves`.
- `outputs`: in request order, each with `source`, `late_joins`, `cost`, `naive_cost`, `sql` and what it `serves`.
- `existing`: each existing cube and what reads it.
- `stats_applied` and `cost_estimate`: present only with cost inputs (see above).
- `distinct_options`: present when an output counts distinct values: the bridge and the sketch of each (see above).
- `refusals`: for each output and pinned cube, every cube of the plan on the same fact table it could not be computed from, with the reason (and a `code` for distinct counts).

Grain columns are named `<table>__<column>` in every cube and sketch; measures keep their names. Shared cubes are named `shared_1`, `shared_2`, ... and their measures after the aggregate and column (`sum_sales__amount`, with `_f1` for a measure filter set).

## Rust

```rust
use kumosql_analysis::cube_plan::{check_rollup, plan_cubes, CubePlanRequest};

let request: CubePlanRequest = serde_json::from_str(&text)?;
let plan = plan_cubes(&request)?;
// Or one proof: Ok(RollupProof { late_joins, sql }) or Err(reason).
let proof = check_rollup(&request.outputs[1], &request.outputs[0], &request.tables);
```

`kumosql_api::cube_plan_json` returns the same document as the CLI.
