# Untangling score

`kumosql_analysis::untangle` scores how tangled a SQL or Dataform pipeline is, as one number a
refactoring loop can drive down: split a giant query into core units, extract repeated logic into
a shared model, drop thin wrapper tables, move bespoke reports into generated cubes, and watch the
score fall. Every number it is built from is in the report, so a change can be explained, not just
measured.

Everything runs offline on the caller's machine. Nothing is executed against a warehouse, nothing
is written, and the report holds table keys, counts and fingerprints only: no SQL text and no
literal values. The same pipeline and options always give byte-identical JSON (ordered maps,
sorted lists, numbers rounded to three decimals, no timestamps or absolute paths).

## API

```rust
use kumosql_analysis::untangle::{
    diff_untangle, parse_usage_csv, propagate_usage, score_pipeline, UntangleOptions,
};

let before = score_pipeline(&pipeline, &UntangleOptions::default());
// ... refactor ...
let after = score_pipeline(&refactored, &UntangleOptions::default());
let diff = diff_untangle(&before, &after);
println!("{:?} by {}", diff.verdict, diff.total.delta); // Improved by -12.5
```

| Function | Returns |
| --- | --- |
| `score_pipeline(&Pipeline, &UntangleOptions)` | `UntangleReport` |
| `diff_untangle(&UntangleReport, &UntangleReport)` | `UntangleDiff` |
| `parse_usage_csv(&str)`, `parse_usage_json(&str)` | `UsageTable` or `UsageError` |
| `propagate_usage(&Pipeline, &UsageTable, &UsageOptions)` | `UsageRollup` |

All report types derive `Serialize` and `Deserialize`; `UntangleOptions` deserializes from JSON
with every field optional.

## The score

Every scored model (a table, view, incremental table, materialized view, plain SQL file or a
model of computed type; assertions, operations, tests and declarations are not scored) costs

```text
cost(m) = multiplier(m) * (curve(c_m) + overhead + duplicated_logic(m) + wrapper_tax(m) + unknown(m))
        + tangle(m)

curve(c) = c + max(0, c - clean_ceiling) ^ exponent
```

and `total_score` is the sum over models. Lower is better.

### Complexity (`complexity`, `table_overhead`)

`c_m` is the structural complexity of the model's SQL from `kumosql_sql::complexity` (weighted
joins, CTEs, subqueries, set operations, CASE expressions, window functions, AND/OR predicates and
nesting). The curve is linear up to `clean_ceiling` (default `10`, the end of the `low` band) and
grows with `exponent` (default `1.5`) above it.

The curve is convex and `curve(0) = 0`, so it is superadditive: `curve(a + b) >= curve(a) +
curve(b)`, strictly once `a + b` passes the ceiling. Inlining two medium models into one query
therefore costs more than keeping them apart (an inlined CTE also adds to `c`). The fixed
`table_overhead` (default `2`) per model makes the opposite mistake cost too: a trivial table that
could be folded into its reader costs its overhead and gains nothing.

Exponents below `1` are read as `1`, so the curve can never reward a god query.

### Duplicated logic (`duplicated_logic`)

Redundant logic is found with the existing detectors and charged to the models that hold a copy,
split evenly between them:

| Sub-component | Detector | Mass |
| --- | --- | --- |
| `exact_duplicates` | `duplicates::duplicate_selects` | `(copies - 1) * nodes * exact_node_weight` (0.25) |
| `near_duplicates` | `duplicates::near_duplicate_selects` | per variant beyond the first: `nodes * similarity * near_node_weight` (0.15) |
| `repeated_case_ladders` | `expression_search::build_index` | per further model with the same ladder (same conditions, results and default): `(branches + 1) * ladder_branch_weight` (1.0) |
| `repeated_join_shapes` | the tables each SELECT joins | per further model joining the same set of tables: `(tables - 1) * join_shape_weight` (2.0); only the largest shared sets count |
| `repeated_source_scans` | `repeated_work::find_repeated_work` | a source (not a model) read directly by `min_scan_readers` (3) or more models: `(readers - 1) * source_scan_weight` (0.5) |

Extracting the repeated logic into one shared core model removes the finding, so the score drops
by the finding's `reducible_score` (less the cost of the new model). `consolidation_targets` lists
the findings, largest first, with the models involved and, for SELECT duplicates, how many models
downstream are affected (from `shared_logic::propose_shared_logic`, unverified).

A duplicated SELECT that contains a duplicated CASE ladder is charged in both sub-components: each
is its own thing to consolidate.

### Wrapper tax (`wrapper_tax`)

`kumosql_pipeline::transform_summary` marks a model `reshape_only` when every output column is a
copy, rename, cast, pivot, unpivot, unnest or label lookup. A reshape-only model that reads at
least one other model is a thin wrapper between core tables and their consumers and pays
`wrapper_tax` (default `3`) on top of its overhead. A reshape-only model that reads only sources
is the usual staging layer and is not taxed.

### Generated models (`multiplier`)

`UntangleOptions::generated` marks generated or declarative models (reporting cubes built from a
spec) by file path pattern, Dataform tag or table name. Their maintenance-related components
(complexity, overhead, duplicated logic, wrapper tax, unknown) are multiplied by
`generated_multiplier` (default `0.05`) instead of `hand_maintained_multiplier` (default `1.0`).
As long as the generated multiplier is the smaller, marking a model generated strictly lowers the
score. Path patterns without `*` match as prefixes (`definitions/cubes/`); with `*` they must match
the whole path, `*` within one folder and `**` across folders.

### DAG tangle (`tangle`)

The tangle component is not scaled by the multiplier: the shape of the graph is the same whoever
writes the SQL.

* **Layer violations** (`layer_violation`, default `4` each). Models are placed in `staging`,
  `core` or `mart` by `UntangleOptions::layers`: explicit tables, Dataform tags, path patterns,
  name prefixes and datasets, then (unless `conventions` is off) common prefixes (`stg_`, `int_`,
  `dim_`, `fct_`, `mart_`, `rpt_`, `agg_`, `cube_`, ...) and folder or dataset names (`staging`,
  `core`, `intermediate`, `marts`, `reporting`, ...). A mart reading another mart, or any backward
  edge (staging reading core, core reading a mart), is a violation. Unclassified models are not
  checked; classify them for this part of the score to apply.
* **Excess depth** (`excess_depth`, default `2` per level). A model's depth is the longest chain
  of models ending at it (a model over sources only is `1`). Levels beyond `max_clean_depth`
  (default `4`) are charged.
* **Diamonds** (`diamond` `1`, `filtered_diamond` `3`). An upstream table that reaches a model
  through two or more of its inputs is a diamond. Only the nearest such table counts (a diamond on
  a staging model is not counted again for every source below it). It is a filtered diamond when
  the paths filter rows differently (the row filters `transform_summary` reports for the models
  along each path differ): re-joining differently filtered copies of the same rows is a classic
  source of silent mismatches.

### Unknowns (`unknown`)

A model whose SQL is empty, does not parse, or cannot be scored for complexity is listed in
`unknown` with its reason (`empty_sql`, `unparsed_model`, `complexity_unreadable`) and is charged
`curve(unknown_complexity)` (default `curve(10)`) in the separate `unknown` component, so making a
model unreadable never lowers the score. Models on a dependency cycle (`on_cycle`) and models whose
transform summary is incomplete (`transform_unknown`, which can hide a wrapper) are also listed.

## The report

`UntangleReport` holds:

* `total_score`, and `usage_weighted_score` when usage was supplied;
* `components`, `duplication` and `tangle`: the score by component (they add up to the total, up
  to rounding);
* `metrics`: raw counts (models scored, hand-maintained and generated, structural complexity,
  models above the ceiling, findings per detector, wrappers, violations, diamonds, depth);
* `models`: every scored model by key, with its layer, maintenance, multiplier, complexity,
  depth, components and total;
* `top_offenders`: the highest-scoring models with their dominant component;
* `consolidation_targets`, `layer_violations`, `diamonds`;
* `usage` and `zero_usage_candidates` (see below), and `unknown`;
* `options_digest`: a digest of the scoring options (usage excluded).

Lists are cut to `top_n` (default `20`) where noted.

## Diff

`diff_untangle(before, after)` returns `verdict` (`improved`, `unchanged` or `regressed`, from the
rounded total), the total and usage-weighted deltas (`after - before`, negative is better),
per-component and per-sub-component deltas, models that improved or regressed (with the
components that changed), and models added or removed. `options_changed` is true when the two
reports were scored with different options, in which case the totals are not comparable.

## Usage

Usage is flat, per table, supplied by the caller (for example exported from a BI tool's audit
log). Nothing is fetched.

CSV (a header row; column names are case-insensitive, unknown columns are ignored):

```csv
table_name,query_count,report_views,dashboard_views,refresh_cadence,tags
mart.rpt_orders_by_region,120,40,15,daily,finance;exec
core.int_shipments,8,,,hourly,
```

JSON, as an array of rows, an object keyed by table name, or `{"tables": [...]}`:

```json
{
  "mart.rpt_orders_by_region": {"query_count": 120, "report_views": 40, "tags": ["finance"]},
  "core.int_shipments": {"query_count": 8, "refresh_cadence": "hourly"}
}
```

`table_name` (or `table`) is required; `query_count` (or `queries`), `report_views` and
`dashboard_views` are non-negative integers (empty or `null` is `0`); `refresh_cadence` (or
`cadence`) is optional text; `tags` are split on `;`, `|` or `,`. Rows naming the same table are
merged: counts add up and tags join; two different cadences are an error. Errors name the row and
column, never the cell's value.

`propagate_usage` matches each name to a model or source (by key or any name
`Pipeline::resolve` accepts, else by the lower-case name of a table a model reads; names that match
nothing are listed in `unmatched`) and rolls usage up the graph. Each table gets its `direct`
counts and `transitive_downstream` amounts:

* `distinct_consumers` (default): a table is credited the direct usage of every distinct table
  downstream of it, once. A consumer reached along several paths (a diamond) is still counted
  once, and cycles are safe because reach is a set. Totals overlap between tables (a source and
  its staging model both carry the report's usage) and answer "how much demand depends on this
  table".
* `split_among_parents`: a table's usage (its direct usage plus what it was credited) is split
  evenly over the tables it reads, so each consumer's usage is shared out rather than repeated.
  Reads inside a cycle are ignored (the cycle members are listed in `cyclic`). Answers "how much
  of the demand is this table's share".

`demand` weights the three counts into one number (`UsageWeights`, all `1.0` by default). With
usage in `UntangleOptions::usage`, the report carries the rollup, each model's `usage_weight`
(`1 + ln(1 + demand)`), `usage_weighted_score` (each model's cost times its weight: cleaning a
high-demand cluster counts more), and `zero_usage_candidates`: scored models with no direct usage
and none downstream, candidates for removal once the usage input is known to be complete.

## From the command line and Python

`kumosql untangle <project-dir> [--usage FILE] [--generated PATTERN]... [--generated-tag TAG]... [--options FILE]`
prints the report as a `kumosql/untangle/v1` document, and `kumosql untangle-diff <before> <after>`
compares two saved documents (see the [CLI reference](cli.md)). Python has `kumosql.untangle` and
`kumosql.untangle_diff` with the same inputs.

## Using it as a hillclimb objective

1. Score the current pipeline and keep the report.
2. Make one change: extract the top consolidation target, split the top offender, drop a wrapper,
   mark a cube generated, or rewire a mart that reads a mart.
3. Score again and `diff_untangle`. Keep the change when the verdict is `improved` (and the
   options digest did not change); the per-model deltas show where the gain came from.

The score measures structure, not meaning: pair each step with the proof and comparison tools
(`shared_logic` verification, `kumosql-prover`, fingerprints or reconciliation) to show the
refactored pipeline returns the same rows.
