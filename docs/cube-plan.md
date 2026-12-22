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
- **Measures**: `{"name", "agg", "column", "filters"}` with `agg` one of `sum`, `count` (no column for `COUNT(*)`), `min`, `max`, `avg`, `count_distinct`. Measure `filters` act like `AGG(...) FILTER (WHERE ...)`. Instead of `column`, a measure may give `expr`: one read-only scalar expression over the fact table's columns, each written `f.column` (the build SQL reads the fact table as `f`), such as `f.amount * f.qty`. Two measures share a cube column only when `agg`, `expr` and filters are identical; a `count_distinct` of an `expr` is computed only at its own grain. `"empty_as_zero": true` makes a `sum` or `count` of no rows 0 instead of `NULL`, as Malloy does; without it the SQL is plain SQL.
- **`pinned`** cubes are built whatever they cost; the rest of the plan is chosen around them and may read them. **`existing`** cubes are already materialized: free to read, never rebuilt. An existing cube may carry `columns`, the physical name of each column the planner reads (`stores__region` is `region_name`), so the proof SQL reads it through a subquery that renames them; existing cubes of a project are read from their models (see [existing cubes](#existing-cubes-as-the-baseline)).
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
- `delta`: present when the request or the project names existing cubes: the plan as **reuse**, **extend** and **new** (see [existing cubes](#existing-cubes-as-the-baseline)).
- `stats_applied` and `cost_estimate`: present only with cost inputs (see above).
- `semantic`: present only with `--outputs`; the share of the spec's measures covered, the query of each one read from the base tables, and a typed reason for each that is not covered (see [semantic inputs](#semantic-inputs-malloy-models-and-output-specs)).
- `distinct_options`: present when an output counts distinct values: the bridge and the sketch of each (see above).
- `sqlx`: present with `--emit-sqlx`: the plan as a patch to the project, one verdict per consumer, the late joins and the build order (see [writing the plan as SQLX](#writing-the-plan-as-sqlx)).
- `refusals`: for each output and pinned cube, every cube of the plan on the same fact table it could not be computed from, with the reason (and a `code` for distinct counts).

Grain columns are named `<table>__<column>` in every cube and sketch; measures keep their names. Shared cubes are named `shared_1`, `shared_2`, ... and their measures after the aggregate and column (`sum_sales__amount`, with `_f1` for a measure filter set).

## Semantic inputs: Malloy models and output specs

Measures are often defined in a semantic layer, not in a hand-written request. `kumosql cube-plan --outputs SPEC --model DIR` reads the Malloy sources in `DIR` (the same reader as `kumosql malloy`, imports followed) and a short **output spec** naming the outputs a report needs, and turns them into cubes. With a request file as well (`cube-plan REQUEST --outputs SPEC --model DIR`), the request's own outputs, pinned and existing cubes, tables and cost model are planned together with the spec's; the request's table declarations win.

```yaml
spec: kumosql/output-spec/v1
tables:                      # optional; a key replaces the source's primary_key
  - {source: orders, rows: 5000000}
outputs:
  - id: sales_by_region
    source: orders           # the base: every path and measure starts here
    group_by: [customers.regions.region_name, placed_on]
    where:                   # row filters on paths from the source
      - {column: customers.segment, op: "=", value: retail}
    measures:
      - revenue                                   # a measure of the source
      - avg_order                                 # revenue / order_count in the model
      - {name: big_orders, expression: "count() { where: amount > 100 }"}
```

The format ([schema](../crates/kumosql-api/schemas/v1/requests/output-spec.schema.json), YAML or JSON, at most 1 MiB, unknown fields rejected) and a runnable example ([spec](examples/cube-plan-output-spec.yaml), [model](examples/cube-plan-model/shop.malloy)):

- **`outputs[].source`**, **`group_by`**, **`where`**, **`measures`**: a measure is the name of a measure of the source (or `join.measure` of a `join_many` source), or `{name, expression?, nullable?}` in Malloy's measure syntax. Setting `nullable: true` marks measures where `NULL` is valid (for example, a ratio with a zero denominator), excluding them from generated `nonNull` assertions in `--emit-sqlx`.
- **`families`** with **`merge`**: instead of `source`, `group_by`, `where` and `measures`, an output may list families (`name`, `source`, `group_by`, `where`, `measures`) combined by `merge: full_outer` (one row per key of any family, the measures side by side; `keys` names the shared grain columns and every family lists their paths in `group_by` in the same order) or `merge: stack` (one family's rows after the other's; `group_by` lists align by position). Each family is planned as its own cube, so each has one row per key and a full outer merge repeats no row. Measure names must be unique across the families of a `full_outer` merge.
- **`tables`**: `rows`, `key` and `distinct` for the table of a Malloy source, by source name.
- **Product-level metadata (`product`, `include_outputs`, `derived_columns`, `invariants`, `non_semantic`, `gaps`)**: all additive and optional, keeping existing v1 specs unchanged:
  - **`product`**: shared `name`, `description`, `grain` (column names shared across outputs), and `row_kinds` (`{name, description?}`). When an output omits columns from `product.grain`, they are listed in `semantic.output_specs[].omitted_grain` and default to `NULL` in emitted SQL/SQLX rather than requiring callers to list `col: null` on every output.
  - **`include_outputs`**: relative `.yaml`, `.yml`, or `.json` paths to split per-family output files (each containing a list of outputs or `{outputs: [...]}`). `load_output_spec` (used by `cube_plan_outputs_with_options`) resolves them relative to the spec directory with lexical and canonical symlink containment checks; paths using `..`, absolute paths, drive prefixes, or symlinks escaping the spec directory are rejected.
  - **`outputs[].row_kind`** and **`outputs[].scope`**: `row_kind` must match a declared entry in `product.row_kinds` when declared; `scope` is a Malloy filter name or read-only SQL predicate validated at load time.
  - **`outputs[].derived_columns`**: declarative post-aggregation columns (`name`, `expr`, optional `nullable`, `description`). `expr` is validated as a single read-only SQL expression without subqueries or DML/DDL and projected on top of the generated cube SQLX.
  - **`invariants`**: declarative product-level business invariants (`name`, `condition`, optional `row_kind`, `description`). Each `condition` is validated as a safe read-only SQL boolean predicate at load time (rejecting DML/DDL, subqueries, statement separators, and clause escaping) and emitted by `cube-plan --emit-sqlx` inside `assertions: { rowConditions: [...] }` (scoped as `NOT (row_kind = '<row_kind>') OR (<condition>)` when `row_kind` is set).
  - **`non_semantic`** and **`gaps`**: explicit `{name, reason, owner?}` declarations (top-level or per-output) for legacy/non-semantic columns or known gaps, surfaced in `semantic` without failing cube planning.

### What a measure maps to

An expression is read into **aggregate atoms** (`amount.sum()`, `count()`, `count(customer_id)`, `sum(x)`, `items.qty.sum()`, each with an optional `{ where: ... }`) combined with `+ - * /`, numbers, other measures of the source and `pick`. Each atom becomes one cube measure on its **base fact** (`SUM`, `COUNT`, `MIN`, `MAX`, `AVG` or `COUNT DISTINCT`, so every roll-up rule above applies); the arithmetic is evaluated after aggregation, at the output's grain, from the rolled-up components. For every covered measure the `semantic` section reports its `base_fact`, `grain`, `additivity` class (`additive`, `min_max`, `decomposable`, `distinct`, `ratio`, `conditional`, `derived`), the `formula` and the `components`, each with the cube-plan output that computes it.

- **Ratios** (`revenue / order_count`, `revenue / nullif(order_count, 0)`) are planned as a numerator and a denominator, each rolled up on its own (`SUM / SUM`); `numerator` and `denominator` name their components. A denominator wrapped in `nullif(denom, 0)` (or `0.0` / `NULLIF`) preserves the exact numerator/denominator cube decomposition and emits `NULLIF(..., 0)` in the consumer `formula`; a denominator that is 0 where it has no value (a sum, or a count over a joined family) is wrapped in `NULLIF(..., 0)` too. Other `nullif(...)` calls are read through `serve` (below). A ratio is never an average of ratios, and an aggregate of a ratio measure (`avg_order.avg()`) is refused with `average_of_ratio`. Plain quotients follow the warehouse's division rule.
- **`pick`** (`pick revenue when region = 'a' else 0`) is a function of the group when its conditions read only the output's `group_by` paths, so it is applied after aggregation. A condition on anything else is refused with `pick_condition_not_on_grain`. The formula in the report shows literals as `?`.
- **Sums across joined sources** (`items.qty.sum()` through a `join_many`) form a family whose fact is the joined source, joined back to the base on the base's key, so a base attribute can group it. The base's own groups are the rows of the result (the **spine** when the base is a dimension such as one row per entity and day): the base is planned as its own cube (a `row_count` measure when it has none) and the joined families are left-joined onto it (`merges`, kind `left_from_base`; where a family has no row the `formula` gives 0 for a sum or count, and a minimum, maximum or average is NULL). The join columns must be a declared key of the base (`primary_key` or a `key` in `tables`), else `reverse_key_unknown`. When a source's `primary_key` names a synthetic dimension defined via `concat(...)` with non-empty literal separators over physical columns (optionally wrapped in `cast`/`safe_cast` to `string` or `coalesce`/`ifnull` with literal defaults), the planner unpacks it into the underlying physical multi-column key; missing/empty separators and opaque or ambiguous key expressions are refused. An aggregate through a `join_one` (`customers.score.sum()`) is not rolled up (`aggregate_across_one_join`): its value depends on Malloy's symmetric-aggregate rules, so it is read from the base tables.
- **Filters and filtered measure references** (`amount.sum() { where: tier = 'gold' }`, `revenue { where: status = 'paid' }`, `where:` of a source, `where` of an output) accept comparisons of a path with a literal (`= != <> < <= > >=`, `= null`, `!= null`, `is null`, `is not null`), bare boolean columns (`is_active`, `not is_cancelled`), `and`, `not`, parenthesized combinations, same-column `=` disjunctions (`status = 'paid' or status = 'shipped'`, collapsed losslessly to `IN`), negated same-column disjunctions (`NOT IN`), and acyclic boolean dimensions defined on the same source. Referencing another measure with `{ where: ... }` combines the outer filter with the referenced measure's filters via `AND` while preserving ratio and additive decomposition (with cycle protection). A filter of a source or an output that is not of these forms is not a cube filter (`filter_not_representable`); in a measure's own filter, cross-column `OR` and `is null` inside an `OR` are folded into the aggregated expression (below).
- **Nested `STRUCT.field` paths**: when a `SchemaFile` is supplied (`translate_output_spec_with_schema` or `cube_plan_outputs_text_with_schema`, or via `--emit-sqlx --schema` in `cube_plan_outputs_with_options`), multi-level non-repeated `RECORD`/`STRUCT` column paths (such as `billing.address.city`) are distinguished from Malloy join aliases in `group_by`, join `on`/`with` predicates, measure expressions, and `{ where: ... }` filters. Repeated (`ARRAY<STRUCT>`) paths and unknown prefixes remain refused.

### Measures the cube planner does not read itself

For a measure it cannot plan, the planner asks the translator of [`kumosql serve`](cli.md#supported-malloy-constructs-in-serve), so both read Malloy the same way:

1. **Rolled up**, when the measure is aggregates over the source's own columns: `sum(amount * qty)`, `sum(coalesce(discount, 0))`, `round(amount.sum())`, a `where:` with `or`. Each aggregate becomes a cube measure with an `expr` (its filter folded in as `CASE WHEN ... THEN ... END`) and the arithmetic goes into `formula`.
2. **From the base tables**, when `serve` compiles it and no cube column can hold it: a join condition with a literal, an aggregate over joined columns, a group-by that is an expression, a join that fans out (counted by primary key, as Malloy does). `measures[].base_table` has the query at the output's grain, the typed `reason` it is not rolled up and the `assumptions` `serve` states, such as that a `join_one` matches at most one row. The measure is `covered`, has no components, and counts in `measures_from_base_table`, not `measures_rolled_up`. The SQL is not part of any cube or of the product SQL of a flat spec, which leaves the column `NULL` with that reason. A plain sum over a `join_many` is offered only when the parent side is joined on its declared `primary_key`.
3. **Uncovered**, when `serve` cannot compile it either: the measure keeps its `reason`, `serve_refusal` says what `serve` could not read and `next_step` what to change or check.

A Malloy sum or count of no rows is 0 in the planned SQL too, also after rolling up from a cube (`empty_as_zero`). Without `--schema`, `serve` takes an unknown name inside an aggregate for a column of the table, so check the SQL's columns where you did not give a schema.

### Join plans and fan-out checks

A `group_by`, `where` or measure-filter path such as `customers.regions.region_name` walks the joins of the base source. Every hop must be a `join_one` (many-to-one) whose `on` condition is a conjunction of column equalities, or `with column` (paired with the joined source's `primary_key`). A hop that can repeat fact rows is never rolled up as many-to-one: `join_fans_out` for `join_many`, `cross_join` for `join_cross`, `join_kind_unknown` otherwise; an unreadable condition is `join_condition_unreadable`, a joined source that is filtered or built from SQL is `joined_source_filtered` or `source_not_a_table`. The `join_plans` of the `semantic` section list each cube's dimensions with the checked steps (`from`, `alias`, `to`, the `on` columns, `fan_out: false`) and an `evidence` for the many-to-one claim: `declared_key` (the join columns are the joined source's `primary_key`, or a `key` of the spec), `with_primary_key`, `join_one_declaration` (the model declares `join_one`, as Malloy trusts it, but no key backs it up; the cube's table gets no key, so fewer roll-ups are proved) or `base_key_declared` (the way back from a `join_many` family to its base).

A chain of two or more hops is planned as one **virtual dimension** named `a>b` (table names, joined with `>`), keyed by the first hop's key; its `definition` is the left-joined chain, which the SQL sketches of the cubes name rather than expand. Malloy joins are left joins, so cubes join dimensions with `kind: left`.

### Coverage

`semantic.share_covered` is `measures_covered / measures_total` over every measure of the spec, and `measures_covered` is `measures_rolled_up` plus `measures_from_base_table`; `measures` lists each one with `covered` and, when it is not, a `reason` of `code` and `detail`. A measure read from the base tables has the same codes in `base_table.reason`. The detail names sources, aliases, columns and measures, never a value. The codes:

| Code | The measure is not rolled up because |
| --- | --- |
| `unknown_source`, `ambiguous_source`, `source_not_a_table` | the source is not in the model, is defined twice, or reads no single table (SQL source) |
| `unknown_measure`, `cyclic_measure`, `expression_unreadable`, `unsupported_function`, `unsupported_expression`, `bare_column_in_measure` | the expression is not a measure of the source, uses itself, cannot be read, or uses a function, string or construct the planner does not read |
| `computed_argument`, `computed_dimension`, `not_a_dimension` | an aggregate argument or a group-by or filter path is an expression, a join, a measure or a view |
| `unknown_join`, `join_fans_out`, `cross_join`, `join_kind_unknown`, `join_condition_unreadable`, `join_key_computed`, `join_key_unknown`, `join_target_unknown`, `joined_source_filtered` | a join cannot be shown to be many-to-one (see above) |
| `aggregate_across_one_join`, `nested_aggregate_path`, `reverse_key_unknown` | an aggregate of a joined source's field cannot be joined back soundly |
| `average_of_ratio`, `aggregate_of_measure` | an aggregate of a measure (a ratio, or another measure) |
| `filter_not_representable`, `pick_condition_not_on_grain` | a filter or `pick` condition cannot be expressed on the grain |
| `label_collision`, `merge_keys_mismatch`, `duplicate_measure_name` | two tables would take one name in a cube, the families of a merge disagree with `keys`, or a measure name repeats |

An output with no covered measure plans no cube; a spec with nothing plannable (and no request) returns an empty plan whose `semantic` section carries the reasons.

Malloy `view:` bodies and `run:` queries are not read (only their names are known to the reader): the spec lists the grouping and measures instead. A group-by that is an expression (`upper(code)`) is read from the base tables. The model folder and spec are read, nothing else is touched.

```rust
use kumosql_analysis::cube_semantic::{
    parse_output_spec, translate_output_spec, translate_output_spec_with_schema,
};
use kumosql_pipeline::malloy_model::read_malloy_dir;

let model = read_malloy_dir(std::path::Path::new("models"));
let spec = parse_output_spec(&text)?;
let translation = translate_output_spec(&model, &spec)?;
// Or with a SchemaFile to disambiguate nested STRUCT.field column paths:
// let translation = translate_output_spec_with_schema(&model, &spec, Some(&schema))?;
// translation.outputs and translation.tables go into a CubePlanRequest;
// translation.report is the `semantic` section.
```

`kumosql_api::cube_plan_outputs_with_options` runs the whole flow on files; `cube_plan_outputs_text` and `cube_plan_outputs_text_with_schema` take the spec text and a model in hand.

## Flat output specs

A flat spec lists what an output **product** needs, its conformed `dimensions` and its `measures`, and lets every measure inherit the rest from its source: the row family it lands in, the source's row filter, how each conformed dimension maps onto the source, and its role-playing bindings. A document is flat when its top level has a key only the flat shape has (`version`, `measures`, `dimensions`, `spec_defaults`, `metrics`, `reads`, `planned`, `layout`); the classic shape rejects those keys, so every classic spec keeps its meaning. A flat spec carries `spec: kumosql/output-spec/v1` or `version: 1`. [`docs/examples/cube-plan-flat`](examples/cube-plan-flat) is a complete example:

```yaml
version: 1
product: sales_summary
outputs:
  - table: reporting.sales_summary
    cluster_by: [region]
dimensions: [month, region]
measures:
  - revenue                                   # a metric of the catalog
  - {measure: revenue, as: shipped_revenue, roles: {date: shipped}}
  - orders.order_count                        # SOURCE.MEASURE
  - refund_amount
  - net_revenue                               # a KPI over revenue and refund_amount
non_semantic:
  - {name: account_manager, reason: Maintained by hand in the CRM export.}
planned:
  - {name: gross_margin, reason: Waiting for the cost feed.}
```

**Where the defaults come from.** `spec_defaults` of the spec, by Malloy source name, and the catalog of a semantic repository: the first `semantic.yaml` in the spec's folder or up to three folders above it. Its `paths` name the `sources`, `metrics`, `dimensions` (and `models`) folders, each kept inside the `semantic.yaml` folder; its `defaults` give `output_layout` and `row_family_column`. The spec's own `spec_defaults` and `metrics` win over the catalog's.

| Source default | Meaning |
| --- | --- |
| `row_family` | The row family its measures land in (default: the source name in upper case). |
| `where` | A row filter applied to every branch of the source. |
| `dimensions` | Conformed dimension name to its path on the source. When a source maps some dimensions, the others are typed `NULL` on its rows. |
| `roles` | Role families (`date`, `department`, `location`, ...), each with a `default` role and the `allowed` roles, each role binding dimensions to paths. |

A measure is `SOURCE.MEASURE`, a metric name, or an entry `{measure (or metric), as (or column), roles, row_where, where, outputs, nullable, aggregation, type}`. `roles` picks one allowed role per family; a role the source does not allow, or a family it does not declare, is refused with the allowed values (`measures[1].roles.date: invoiced is not an allowed date role of orders (allowed: ordered, shipped)`). `where` filters the measure; `row_where` puts it in a branch of only the matching rows. `aggregation` (`additive` by default, `semi_additive`, `distinct_within_row`, `ratio`, `non_additive`) is checked against how the measure rolls up (`aggregation` check). `reads` overrides `roles`, `where` or `row_where` wherever a name is read, KPI components included.

**KPIs.** A metric or entry of `kind: kpi` is SQL over `components`, computed after aggregation. Components are metrics, `SOURCE.MEASURE`s, measures of the KPI's `source`, or other KPIs, expanded recursively; a cycle is refused with its path (`KPI cycle a -> b -> a`). Components that are not product columns are carried as hidden measures. A KPI whose components come from one branch is computed on its rows; one that spans branches gets its own row family (`KPI_<NAME>`, stacked) or is computed on the joined rows. `kpis[].covered` says whether every component was planned.

**Branches and layout.** Measures are batched into one branch per `(source, row_family, dimension mapping, roles, row_where)`, each planned as one output (`<table>.<row family>`). `layout: stacked` (the default) puts each branch's rows one after the other: a `row_family` column (named by `row_family_column`) when there is more than one branch, and a typed `CAST(NULL AS T)` for every column a branch has no value for. `layout: joined` gives one row per key of the dimensions every branch has; the others are carried as attributes and the `join_keys` check is `unproven`. Branches of the same grain must give values to disjoint measure columns (`disjoint_measures` check). A stacked product also gets structural assertions: `row_family IN (...)` and, per row family, the columns that must be `NULL` on it; `--emit-sqlx` writes them, with the spec's `invariants`, as `rowConditions`.

**Time grains.** A dimension bound to a truncation, `order_date.month`, a source dimension defined as one (`order_month is order_date.month`), or `DATE_TRUNC(order_date, MONTH)` (and its `TIMESTAMP`/`DATETIME` forms), is planned at the date and rolled up in the product: `SUM` of sums and counts, `MIN`/`MAX` of minimums and maximums, and `SUM` of a distinct count of the truncated date itself. A distinct count of another column or an average is not rolled up; it is uncovered with a reason.

**The report.** `semantic.products` gives, per product: its `columns` (kind, type, aggregation, what each reads and which row families populate it), `branches` (planned output, roles, row filters, the column each dimension comes from), `kpis`, `verification`, `assertions`, `planned` and `non_semantic` (reported, never emitted), and `sql`: the product as one query over its branches' planned outputs, never run. `notes` say what was left out of the SQL and why. With `--emit-sqlx`, each product becomes a `type: "table"` model reading the cubes (`sqlx.products`), named after its `table`, with its description, tags, `clusterBy` and `rowConditions`, and a comment listing what it does not build; a name the project already uses is skipped with `product_name_in_use`.

What a flat spec does not do yet: `--model` is still needed (the catalog's `paths.models` is not used for it); a measure whose formula is a `pick` or reads a joined source's cube has no value in the product SQL (it is reported with a reason); and a role binding or source mapping must be a path or one of the truncations above.

## Plan a project's own models

`kumosql cube-plan --project DIR --from-models` makes the request from the project. Each aggregate model that builds a table is an output, [read as a cube](#how-a-model-is-read-as-a-cube), with its full table name as its id. Models selected with `--existing-*` are the baseline and not outputs.

```bash
kumosql cube-plan --project . --from-models --emit-sqlx
kumosql cube-plan --project . --from-models | jq .derived.request > request.json
```

`derived.request` is the request that was planned. It has no table sizes, so the costs are those of the [cost model](#cost-model)'s defaults: give `--stats`, or save the request, add `tables` and plan it again. `derived.not_outputs` lists each other model that builds a table with the `code` and `detail` that say why it is no output, with the codes of [`unread`](#existing-cubes-as-the-baseline).

## Existing cubes as the baseline

Projects that already maintain shared aggregate models should not get new cubes that overlap them. `kumosql cube-plan REQUEST --project DIR --existing-schema agg_* ` reads the selected models of the Dataform project in `DIR` as existing cubes (fact table, joined dimensions, grain, row filters and measures parsed from the model's query), plans against them, and reports the plan as a delta. Selection is by **schema** glob (`--existing-schema`), **name** glob (`--existing-name`, matched against the model and table name) or **tag** (`--existing-tag`); a model matching any criterion is a cube. All three repeat, and the `existing_cubes` key of [`kumosql.yaml`](config.md) supplies them (`schemas`, `names`, `tags`) when the flags are absent. The project is read from local files; nothing is run, written or fetched. The cubes a request declares under `existing` are in the delta too.

```bash
kumosql cube-plan request.json --project . --existing-schema "agg_*" --existing-tag shared_cube
```

`delta` has five parts, every list in a fixed order:

- **`reuse`** (request order): outputs an existing cube answers. Each has the `cube`, a `proof` and the cost of reading the cube against the base tables. The proof is the roll-up proof of every other roll-up of the plan, from the [rules above](#roll-up-rules), with the SQL that computes the output from the cube (the cube's own column names, renamed to the planner's in a subquery). When several cubes prove, the cheapest is named, ties by id. An output with a proof from an existing cube reads it in the plan whatever the cost model says: `outputs[].source` is the cube and no shared cube is built for it.
- **`extend`** (by cube id): existing cubes that would answer outputs if they gained something. `adds` lists the new `grain_columns`, the `joins` that supply them (only joins that keep every fact row exactly once) and the new `measures`; `serves` has each output with its proof **from the extended cube** (`extended`, with a build sketch in `extended_sql`). The extension is the smallest the search finds: grain columns are dropped first, then measures, while the proof still holds. `impact` says what it does to the cube's current readers, the models of the project that read it:
  - `additive`: only measures were added. Existing columns and rows are unchanged; a reader that selects `*` gains columns.
  - `row_count_changes`: a grain column was added, so the cube has more rows (`rows_before`, `rows_after` are estimates). Every reader that aggregates, counts or joins on the cube sees different results unless it re-aggregates to the old grain, so every reader is listed with this effect.
  
  The plan reads an extended cube like an existing one (`outputs[].source` is the cube), so `planned_cost` does not include building the extension: `rebuild_cost` is the cost-model cost of rebuilding the extended cube. The model's SQL is not rewritten.
- **`new`** (request order): outputs no existing cube answers or could answer, with the `source` the plan computes them from (`base` or a shared cube) and, per existing cube on the same fact table, why it was not reused (`reuse`, the roll-up rule that failed) and why no extension helps (`extend`).
- **`existing_cubes`**: every cube read, with its `model`, `path`, `readers` and the output columns of the model that were not read as a measure (`skipped_measures`).
- **`unread`**: selected models that could not be read as cubes, each with a typed `code` (`sql_unparseable`, `shape_not_representable`, `fact_not_a_table`, `join_not_representable`, `filter_not_representable`, `ambiguous_column`, `not_an_aggregate`, `grouping_not_representable`, `grain_not_representable`, `group_by_not_selected`, `no_measure_read`, `name_collision`, `incremental_table`, `unknown_kind`, `has_operations`, `masked_expression`). Models whose stored table need not equal their query are never reuse or extend candidates and are listed here: incremental tables (they hold rows merged or appended over past runs), models of computed (unknown) kind, models with pre or post operations, and models with unresolved Dataform expressions. Disabled models are not selected at all.

What is never proposed:

- **Reuse needs a proof.** An output is reuse only when the roll-up rules prove it, so these are never reuse: a filter on a column the cube's grain does not keep, `COUNT DISTINCT` of a column outside the grain, `AVG` over a coarser grain than the cube (it needs a `SUM` and a `COUNT`; an `AVG` at the cube's own grain is a copy), and a cube that keeps only rows an output does not (a stricter filter). They are `extend` when adding columns would make the proof pass, else `new`.
- **A cube is not extended** when it keeps only rows the output does not (adding columns cannot widen it), when it joins a table in a way that can drop or repeat fact rows and the output does not join it the same way, or when a join the output needs would.

### How a model is read as a cube

The reader is strict, because the proof rests on the cube's definition being exactly what was read. A model is a cube when its query is one `SELECT` over a plain table (the fact), optionally `INNER` or `LEFT` joined to other plain tables on `fact.column = dim.column` (joined by `AND`), with a `WHERE` that is a conjunction of comparisons of a column with literals (`= != < <= > >=`, `IN`, `NOT IN`, `IS [NOT] NULL`, `BETWEEN`), a `GROUP BY` of plain columns (by name, position or `ALL`; a select alias is read only when it is its own column, `f.channel AS channel`, because a name that is both an alias and a column of a table is settled by the warehouse's schema) that are all selected, and aggregates `SUM`, `COUNT`, `MIN`, `MAX`, `AVG` of a column, `COUNT(*)` or `COUNT(DISTINCT column)`.

- A shape outside this is `unread` with a code, never guessed: `WITH`, set operations, `DISTINCT`, `HAVING`, `QUALIFY`, `LIMIT`, `ROLLUP`, `CUBE`, grouping sets, derived tables, other join kinds, an unreadable `WHERE` condition (a function of a column, `OR`, `= NULL`) or a grouping expression (`DATE_TRUNC(day, MONTH)`). Dropping a filter or a grain expression would make the cube look looser or coarser than it is.
- A select column that is not a plain grain column or a readable aggregate (a ratio, `SUM(DISTINCT x)`, a conditional aggregate, a column with no name) is left out of the measures and listed in `skipped_measures`: the cube then offers fewer measures, which only makes the planner more careful.
- Tables are matched to the request's table names by the full name, `dataset.table` or the table name alone (case-insensitive) when exactly one request name fits and the project has no other table of that name; qualify the request's names to tell same-named tables apart. A table the request does not name keeps its full name, so no output reads it. An `INNER` join counts as `every_row_matches` only when the request declares the same join with that flag.
- Rows are estimated when the cube declares none.

The reader is the library type `kumosql_analysis::cube_existing::ExistingCube` (a `CubeSpec` with its model, readers and physical column names); `plan_cubes_against` plans a request against any such cubes.

## Writing the plan as SQLX

`kumosql cube-plan REQUEST --project DIR --emit-sqlx` turns the plan into a patch to the Dataform project in `DIR`: the cubes as models, the consumers rewired to read them, and what could not be proved listed with a reason. The `sqlx` section of the document holds it. The project, the convention file, the documentation pages and the schema snapshot are read; nothing is written and no SQL runs. The patch is a unified diff (`sqlx.patch.diff`, relative to the project folder, `git apply` accepts it) and the whole new text of each file (`sqlx.patch.files[].contents`).

```bash
kumosql cube-plan request.json --project . --emit-sqlx --conventions docs/model_conventions.yaml \
  --schema schema.json --schedule DAILY=06:00 --schedule NIGHTLY="30 2 * * *" > plan.json
```

An output of the request is the **consumer** of the model of the project whose table name is its `table` (else its `id`): `shop.sales_by_region`, `sales_by_region` when that names one model. The model is read from its own query, not from the request's description of it.

### The cubes

Every pinned and chosen shared cube becomes a model with `type: "table"`: a table rebuilt from its query on every run, never incremental, so it holds exactly its query. The model follows the project:

- **Name, schema and folder**: the convention file's `name_prefix` and `schemas`, else the project's default dataset; the folder where the project keeps the models of that schema. A name the project already uses is not overwritten: the cube is skipped (`cube_name_in_use`) and its consumers stay as they are.
- **References**: every table the project declares is written as `${ref(...)}` in the style the project writes (`ref("name")` or `ref("schema", "name")`); a table it does not declare stays as written and is listed in `notes`. A cube that reads another cube reads it through `ref()` too.
- **Config**: `tags` (the convention's `required_tags`, and the schedule tag below), a description when the convention requires one, and `assertions` with `uniqueKey` (the cube's grain, a proved fact), `nonNull` (the columns its filters reject `NULL` for, or documented keys, excluding measures marked `nullable: true` and omitted `product.grain` columns), and `rowConditions` (product-level `invariants` from an output spec, scoped to `row_kind` when set). Every field is in `cubes[].config` with the source of its value, as in [`to-sqlx --project`](refactor.md).
- **Partitioning and clustering** (`bigquery.partitionBy`, `bigquery.clusterBy`) on the cube's grain, only where the source has the column. The convention file's `partition_by` and `cluster_by` (a column, or `table.column`) win: a cube is partitioned and clustered on them when its grain has them, and a configured column the grain lacks is reported in `storage.notes`, not replaced. Without them, the first grain column the schema snapshot types `DATE`, `DATETIME` or `TIMESTAMP` partitions the cube (`TIMESTAMP_TRUNC(col, DAY)` for a timestamp), and up to four other grain columns with at least 1,000 distinct values (declared in the request or from `--stats`) cluster it, most distinct first, leaving out types that cannot cluster (`FLOAT64`, `ARRAY`, `STRUCT`, `JSON`) and columns the snapshot's table lacks. Without a schema snapshot nothing is partitioned, and the note says why.

### The consumers

Each output that names a model gets a verdict in `consumers`:

| `verdict` | Meaning |
| --- | --- |
| `proven` | The model is rewritten in the patch to read the cube, keeping its own column names and order. `kind` is `filter_only` (the model's grain is the cube's, with filters on grain columns), `roll_up` (it aggregates the cube further) or `late_join` (it also joins dimensions after the aggregation). `parity_sql` is the read-only comparison below. |
| `untouched` | The model is not in the patch. `reason` is typed. |

A rewrite is proved by the [roll-up rules](#roll-up-rules) from the cube to the model's own query, plus the **late join** rules below. Nothing else moves a model. The reasons a model stays untouched:

| Code | Why |
| --- | --- |
| `no_project_model`, `ambiguous_model` | No model, or several, have the output's table name. |
| `incremental_table`, `unknown_kind`, `has_operations`, `masked_expression` | The model's table need not equal its query (see [how a model is read as a cube](#how-a-model-is-read-as-a-cube)). |
| `sql_unparseable`, `shape_not_representable`, `fact_not_a_table`, `join_not_representable`, `filter_not_representable`, `ambiguous_column`, `not_an_aggregate`, `grouping_not_representable`, `grain_not_representable`, `group_by_not_selected`, `no_measure_read` | The query is not one the planner can read as a cube. |
| `columns_not_read` | An output column of the model (a ratio, a conditional aggregate, ...) is not a measure the planner understands; a rewrite could drop it. |
| `not_served_by_a_cube`, `served_by_existing_cube`, `source_is_an_output` | The plan computes the output from the base tables, from a cube that already exists (its readers are not rewritten), or from another output. |
| `cube_not_generated` | The cube it needs was skipped (`cube_name_in_use`). |
| `join_shortcut_assumption` | The plan dropped a dimension join on a contract's assumption, so the cube is not proved equal to the model's query. |
| `no_rollup_proof` | The roll-up proof failed; `detail` names the rule. |
| `join_may_fan_out`, `join_key_not_in_grain`, `inner_join_may_drop_rows`, `join_differs_from_cube` | A late join is not safe (below). |
| `column_not_mapped`, `rewrite_not_written`, `file_not_found` | The rewrite could not be written back to the model's file. |

### Late joins

A dimension the model joins that its cube does not may be joined after the aggregation only when all of these hold; `late_joins` lists every such join with the facts it was judged on and whether it `moved`:

1. every fact-side join column is in the cube's grain (`keys_in_grain`);
2. the join cannot fan out: its dimension columns are the dimension's declared `key` in the request's `tables` (`unique_key`);
3. it cannot drop rows differently: a `left` join, or an `inner` join the request declares `every_row_matches` (`preserves_rows`).

The roll-up proof itself accepts more (it also moves joins that can fan out); the patch is stricter, because it is built to be applied. A join that fails a rule is not moved, the model is untouched, and the reason is typed. Keys from contracts and documentation pages are not read here: declare the key in the request.

### Parity

`parity_sql` of a proven consumer is one read-only query: the cube and the cubes it reads inlined as CTEs from their build queries over the current tables, the model's current query, the rewrite, and the number of rows only in the current result (`current_only`), only in the rewrite (`rewrite_only`) and in each (`current_total`, `rewrite_total`). Both counts of differing rows are 0 when the rewrite returns the same rows. It is not run; a floating-point `SUM` re-aggregated in another order can differ in the last digits.

### Build order

`build_order.steps` lists the cubes in the order to build them: a cube after every cube it reads (`after`), then by the time it must be fresh. With tag schedules (`--schedule TAG=WHEN`, or `schedules` in [`kumosql.yaml`](config.md)), the time a cube must be fresh is the earliest schedule among the models that read it, and among the cubes that read it (`refresh_before`, `HH:MM`); the cube is tagged with that schedule's tag (`tag`, and in its config) so it runs with its earliest reader and before it, in the same run. `WHEN` is `HH:MM` or a daily cron expression `M H * * *`; another expression is reported in `build_order.notes` and not used. With no schedules the basis is `dependency` and the note says so: no project data says when anything runs.

## Rust

```rust
use kumosql_analysis::cube_plan::{check_rollup, plan_cubes, CubePlanRequest};

let request: CubePlanRequest = serde_json::from_str(&text)?;
let plan = plan_cubes(&request)?;
// Or one proof: Ok(RollupProof { late_joins, sql }) or Err(reason).
let proof = check_rollup(&request.outputs[1], &request.outputs[0], &request.tables);
```

```rust
use kumosql_analysis::cube_existing::{read_existing_cubes, ExistingSelector, NameContext};
use kumosql_analysis::cube_plan::plan_cubes_against;

let selector = ExistingSelector { schemas: vec!["agg_*".into()], ..Default::default() };
let found = read_existing_cubes(&pipeline, &selector, &NameContext::from_request(&request));
let plan = plan_cubes_against(&request, &found.cubes, &found.unread, &[], true)?;
let delta = plan.delta.expect("existing cubes were asked for");
// delta.reuse, delta.extend, delta.new
```

`kumosql_api::cube_plan_json` returns the same document as the CLI.
