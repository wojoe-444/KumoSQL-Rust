# Site data

KumoSQL output for [monorail-default-company](https://github.com/wojoe-444/monorail-default-company), the Dataform project of the fictional MonoRail Transit company: 26 models (12 views, 11 tables, 3 assertions) over 35 declared BigQuery sources, 220 model columns. It is static analysis of the SQL only. No warehouse was queried.

Regenerate it from a checkout of that repository:

```sh
MONORAIL_DIR=../monorail-default-company cargo test -p kumosql-mcp --test site_data -- --ignored
```

Each file sets `window.KUMO.<name>`. A page loads only the files it uses with `<script src="../../data/<name>.js">`, before `../../assets/kumo.js`. That works both from disk and on GitHub Pages, with no `fetch`.

Table keys are fully qualified: `monorail-sample.<dataset>.<table>`. Models compile into datasets ending in `_company_dev`, for example `monorail-sample.finance_reporting_company_dev.budget_variance`. Sources keep their own dataset, for example `monorail-sample.finance.supplier_invoices`. `Kumo.short(key)` in `assets/kumo.js` gives the display form `finance_reporting.budget_variance`. A column is `{table, column}` (pipeline types) or `{node, column}` (reports and traces).

## `project.js`: `KUMO.project`

| Field | What it is |
| --- | --- |
| `models` | `{key: Model}`. Model fields: `kind` (`table`, `view`, `incremental`, `assertion`, `operation`), `name`, `target`, `path` (`definitions/...sqlx`), `description`, `tags`, `dependencies`, `output_columns` (array of names), `columns_doc` (`{column: {description}}`), `non_null`, `unique_keys`, `partition_by`, `cluster_by`, `sql` (compiled SQL), `raw_text` (the SQLX file). |
| `sources` | `{key: {target, columns, columns_doc, schema}}`. `columns` are the column names the declaration lists. `schema` is null: no types were supplied. |
| `upstream` | `{key: [keys it reads]}` for every model. |
| `downstream` | `{key: [keys that read it]}`. |
| `topological_order` | The 26 models in build order, inputs first. Sources are not listed; they come before everything. |
| `column_docs` | `{key: {column: {description}}}` for models and sources. |
| `diagnostics` | Load problems (empty for this project). |
| `source_repo`, `source_commit`, `kumosql_version`, `kumosql_commit` | Provenance, shown in the footer. |

## `lineage.js`: `KUMO.lineage`

- `explain`: `[{column: {table, column}, lineage}]`, one per model column (220). `lineage` is the `ColumnLineage` record:
  - `sources`: `[{table, column}]`, the immediate upstream columns.
  - `transform`: `passthrough`, `rename`, `computed`, `aggregated`, `windowed`, `literal`, `union` or `unknown`.
  - `status`: `traced`, with `reason` set when it is not.
  - `expression`: the SQL, for example `COUNT(boardings)` or `SAFE_DIVIDE(total_actual_cost_usd, budget_usd)`.
  - `aggregation_keys` and `partition_keys`: the GROUP BY or PARTITION BY columns.
  - `filters`: the `ColumnFilter`s that reach the column, as below.
  - `steps`: per-scope steps (`{scope, reference, expression}`), for example for UNION branches.
- `report`: the same records in report form, as `{node, column, sources: [{node, column}], transform, expression, aggregation_keys, filters, status, complete}`.
- `model_filters`: `{model key: {rows: [ColumnFilter], values, outer_join_matches, scalar_subquery_filters}}`.
  - A `ColumnFilter` is `{kind, condition, scope, effect, columns: [{table, column}], columns_complete, touches, incremental_only}`.
  - `kind` is `where`, `join`, `having`, `qualify`, `exists` or `in_subquery`.
  - `effect` is `limits_rows`, `matches_only` (an outer join: unmatched rows stay), `excludes_rows` or `feeds_value`.
- `dead_columns`: `{model key: [columns nothing in the project reads]}`.
- `consumed_columns`: `{model key: [{table, column}] it reads from its inputs}`.
- `completeness`: `{complete, gaps, by_code, views: {lineage, impact, graph, dead_columns}}`.

## `traces.js`: `KUMO.traces`

- `pipeline`: `{"<table key>.<column>": ColumnTrace}`, the full upstream trace of every model column.
  - The trace fields are `{column, complete, sources: [{node, column}], unknown, hops}`. `sources` are the ultimate source columns.
  - Each hop is `{column, model, transform, expression, aggregation_keys, sources: [{node, column}], status, where, join_on}`. `where` and `join_on` hold the filters at that hop.
- `mcp`: the same columns as the MCP `trace_column` tool answers them. Each answer is `{answer: "<one-sentence summary>", computed_by, counts, from, sources, via_models, hops, filters_by_model, next}`. These are good for text views.

## `impact.js`: `KUMO.impact`

- `tables`: `{key: ChangeImpact}` for dropping each model or source.
- `columns`: `{"<table key>.<column>": {drop_column?: ChangeImpact, change_expression?: ChangeImpact}}`. It covers every model and source column that something reads (203).
- A `ChangeImpact` is `{target, kind, affected: [AffectedModel], unknown, complete, terminal, safe_to_delete, safe_to_delete_note, ...}`.
  - An `AffectedModel` is `{model, severity, via, distance, columns, reasons, path, owned}`.
  - `severity` is `breaks`, `changes_values`, `may_change_behavior` or `breaks_indirectly`.
  - `via` is `output_column`, `condition_only` or `model_dependency`.
  - `path` runs from the changed table to the affected model.
- `mcp`: `{key: answer}` from the MCP `impact` tool (drop table), with an `answer` sentence and `affected: [{model, depth, effect, via}]`.

## `tables.js`: `KUMO.tables`

- `describe`: `{key: answer}` from the MCP `describe_table` tool, for every model and source. The fields are:
  - `answer` (one-sentence summary), `kind`, `file`, `role`, `tags`
  - `grain`, `grain_status`, `grain_origin`
  - `columns` (`"name = meaning"` lines, for example `col:finance.monthly_budgets.report_month` or `agg:SUM(...)`), `column_notes`
  - `reads`, `read_by`, `own_filters`, `unused_columns`, `facts`, `definition_conflicts`, `rows_comparable`
  - `unknown: [{what, reason}]`, `next`
- `profiles`: `{model key: TableProfile}`.
  - The fields are `{table, grain: {keys, status: derived|declared|unknown, reason}, attributes, row_scope: {comparable, filters, reason}, complete}`.
  - Each attribute is `{column, meaning, transform, status, sources, equality_only}`.
- `roles`: `{key: {role: fact|dimension|bridge|unknown, confidence, reason, signals: [{kind, detail, points_to, strength, available}]}}`.
- `grain_claims`: `{table: {keys, origin, kind, in_project}}`. These are grains stated outside the SQL, here from the Malloy models' `primary_key`.

## `checks.js`: `KUMO.checks`

- `project_checks`: the MCP `project_checks` answer. It has 28 `definition_conflicts`: one column name defined differently in several models.
- `list_tables`: the MCP `list_tables` answer.
