# Targeted lineage and column impact

A whole-graph `kumosql lineage` run writes a row for every column of every model, which is hundreds of megabytes on a large project. Most questions are narrower: where does this column come from, and what breaks if it changes. These options answer them without analyzing or printing the rest. Everything runs on your machine, reads only the files you name and writes nothing.

## One node: `lineage --model`

```sh
kumosql lineage --compiled-graph graph.json --model fct_sales --column doubled --depth 2
```

| Option | Meaning |
| --- | --- |
| `--model MODEL` | A model or declared source, named as in a table reference (`fct_sales`, `shop.fct_sales` or the full key). It must be unique in the graph. |
| `--column C` | One output column of the model. `a.b` is field `b` of the struct column `a`. Without it, every column of the model is followed. |
| `--depth N` | Hops above and below the node. Without it, everything upstream and downstream. |

`--model` needs `--project DIR` or `--compiled-graph FILE` (`--jobs` and `--schema` work as before; edges that come from job SQL say so). The report is the usual `kumosql/lineage/v1` document, limited to the node, with three additions:

- `target`: the resolved `model`, the `upstream_models` and `downstream_models` within `--depth` (nearest first), `models_total` and `models_analyzed`.
- `edges`: one entry per hop of column lineage, sorted by direction, distance and column. Each has `from` and `to` (`node`, `column`, and `field` for a struct field), the `transform` of the column it builds (`passthrough`, `rename`, `computed`, `aggregated`, `windowed`, `literal`, `union` or `unknown`), its `status`, `source` (`project` for the SQL of a model, `jobs` for loaded job SQL, `views` for a view of `--views`), `direction` (`upstream` or `downstream` of the node) and `distance` from the node.
- `column_lineage`: the usual rows, for the node's columns and every column on an edge.

### What is analyzed

KumoSQL first reads the table-level graph of the whole project, which needs each model's SQL to be parsed for its tables. It then traces columns only for the node, the models within `--depth` above and below it, and every ancestor of those (a column resolves against the output columns of what it reads, so those must be known). Models that are neither ancestors nor descendants are not column-traced; a model with SQL that cannot be traced does not slow the answer or change it. `target.models_analyzed` counts the models traced out of `models_total`.

`complete` and `gaps` describe only the models traced. The whole-graph report is unchanged. `gap_details` says where each gap is: the model, table or file (`asset`), its `code`, and the views that a `blocking` gap makes incomplete (`effect`).

## Counts: `--summary`

`--summary` prints counts and no rows or edges. `summary.upstream` and `summary.downstream` each give `edges`, the distinct far-end `columns` and `models`, and the edges `by_transform` and `by_source`. Without `--model`, `summary.upstream` counts every edge of the graph. `--summary` cannot be combined with `--format`.

## Records: `--format ndjson`

`--format ndjson` writes one JSON object per line instead of one document: one record per edge, in the order of `edges`, with nothing else on stdout. Without `--model` that is every hop of the graph, one level each (`direction` `upstream`, `distance` 1), so a large project can be processed line by line. `--pretty` has no effect. Each line stands alone:

```json
{"command":"lineage","direction":"downstream","distance":1,"from":{"column":"doubled","node":"acme.shop.fct_sales"},"kumosql_version":"0.4.4","record":"edge","schema":"kumosql/lineage/v1","source":"project","status":"traced","to":{"column":"total","node":"acme.shop.rpt_daily"},"transform":"aggregated"}
```

The records follow the published schema: `kumosql schema lineage` (the record is the third alternative of its `oneOf`). A consumer record (below) is another `record` kind.

When the report is not complete, the last line says so and why, so a consumer that reads only records does not miss it:

```json
{"command":"lineage","kumosql_version":"0.4.4","reasons":["unexpanded_star"],"record":"incomplete","schema":"kumosql/lineage/v1"}
```

## One column and its readers: `impact`

```sh
kumosql impact . --target reporting.fct_sales.amount --usage exports/usage.csv --jobs exports/jobs.json
```

`--target TABLE.COLUMN` names the column in place of `--table` and `--column` (the text after the last dot is the column). With a column, the report gains `column_impact`:

- `edges`: every column built from the target, hop by hop, each with its `transform`. A column built through several columns is listed once per hop. `source` is `project` for the SQL of a model, `jobs` for tables written by the jobs of `--jobs` and `views` for the views of [`--views`](cli.md#views-defined-outside-the-project).
- `consumers`: the readers outside the project (from `--usage`) of the target and of each of those columns, one entry per consumer and column. A reader that says which columns it reads is listed only when it reads the column (or `*`); one that does not say is listed, with `columns_known: false`. `via` is the column of the project it reads, `distance` is the hops from the target (0 for the target itself) and `source` says where it comes from: `bi` (workbooks, dashboards, notebooks), `jobs` (scheduled jobs and queries), `warehouse` (warehouse readers and service accounts) or `other`.
- `summary`: counts of both, by transform, source and consumer type.

`--jobs PATH` takes a job history export, manifest or job folder, as for `lineage`. Its SQL joins the project's lineage, so columns of tables that jobs write appear as downstream columns labeled `jobs`. `--depth N` stops the walk after N hops. `--summary` keeps only `summary`. `--format ndjson` writes the `edges` and then the `consumers` as records (`record`: `edge` or `consumer`, `command`: `impact`) and needs a column. The change report of `impact` (`affected`, `external_consumers`, ...) stays, and `--jobs` adds the [reads that the history records](cli.md#readers-from-job-history-and-reports) to it as `observed` and `queried`.

A usage export is a record of readers seen, not of every reader: an empty `consumers` list is not proof that nothing reads the column.
