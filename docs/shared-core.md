# Finding shared cores

`kumosql shared-core` answers one offline question: **which models write the same joins and derived columns again, and what one base could they read instead?**

```sh
kumosql shared-core PROJECT_DIR --schema schema.json
```

The command returns a `kumosql/shared-core/v1` document (`kumosql schema shared-core`). It traces every model through CTEs, subqueries, in-repo models and stand-in hints down to base columns, groups the models that repeat join edges and derived expressions, and proposes per group an existing model as the base, or a new unfiltered core when none fits.

## Which table is the base

An existing **canonical** table is preferred over a new table and over an ad-hoc report, even when no consumer can be rewritten over it automatically. It must hold at least half of the cluster's joins, be unfiltered, and be read by other models or named as shared (`core`, `base`, `dim`, `fact`, `int`, `enriched` and the like in its dataset or table name). A model nothing reads, or one named as a report, is not canonical unless its name says it is shared.

- **Lineage.** Joins count through every upstream model and every branch of a `UNION`, including models too large to inline. A join on a union column is read as a join on the source column when all branches agree on it. Lineage only finds bases; it never justifies a rewrite.
- **Grouped and deduplicated tables.** A `GROUP BY` or `QUALIFY ROW_NUMBER() = 1` table is a base only when it is canonical and as fine as its consumers: one row per route cannot serve a model that reads a row per stop. A consumer it is too coarse for says so in `notes`.
- **What it lacks.** When no rewrite can be written over the base (it groups, deduplicates or unions), `base.columns_to_add` still lists the source columns and expressions its consumers need and it has no equal column for, `base.joins_to_add` the core joins it lacks, and `base.sql` is `null` if there is anything to add, unless the base can be given columns by key: then `base.sql` has every column with one value per row of the base, and `base.notes` names the finer ones it leaves out.

## What a cluster says

- **Residuals never block.** Filters, date ranges, grain and extra columns do not keep models apart. They are what each consumer keeps on top of the base (`consumers[].residual`).
- **Grouping.** Models that repeat two or more of the same joins (calendar joins aside) belong to one cluster, whatever lookup joins or own definitions each adds: those are residuals and `conflicts`. Models that each repeat such a core and share at most one join of it have different cores and stay apart, so one common join does not chain them together.
- **Ranking.** Actionable clusters come first: those with an `existing` base (even when no rewrite could be written), a base with `sql` or a consumer with a rewrite. A `new` base with neither ranks after all of them, whatever its score. Within each, clusters rank by repeated logic removed (`score`), then by `id`: joins weigh 3, CASE expressions 3 to 8 by branches, other derived expressions 1. `removed` counts each kind.
- **Real tables only.** A base is never built on something that is not a table, such as the result of a set operation or an unnested array. A cluster with no real table to build on and no existing base is left out and counted in `skipped` as `cluster_without_a_real_base_table`.
- **Rewrites and checks.** Each consumer carries `rewrite_sql` (the model as a thin query over the base) and `check_sql`. The check compares the rewrite with that model's own old query. It never compares consumers with each other. `expect` is `violations = 0`.
- **Staging mirrors count as their source.** A model that copies one source table, even through joins of that table to itself on its key or a `LEFT JOIN` to its own previous rows, shares table names and joins with that source. A filtered or deduplicating copy still clusters, but never stands in for the source in a rewrite.
- **Joined rollups stay.** A joined subquery that groups, ranks or filters its table is kept as a derived table: the consumer joins it to the base.
- **A base that cannot be followed keeps its query.** An existing model built on a `UNION`, or grouped or deduplicated, is not rebuilt. `base.sql` is its own query with the missing columns `LEFT JOIN`ed on a key it already holds, and consumers read it with their own query, keeping only the rows that key is set on. That it holds each row of the key's table exactly once is assumed, said in `base.notes`, and left to each `check_sql`.
- **A model can keep its own query.** Where the thin query cannot be rebuilt from the model's flattened reading, or the model says `DISTINCT`, the rewrite is the model's own SQL: in each `SELECT` that writes the core joins, the tables the base covers become one read of it (`AS core`). Its other joins (lookup CTEs included), `GROUP BY`, `HAVING`, `QUALIFY`, `LIMIT`, windows, subqueries inside expressions and outer scopes stay as written; a subquery's reads of the covered tables become reads of the base. A note says when a `LIMIT` can make the check compare different rows. A `SELECT` the base does not fit keeps its own tables, and a note says why. The base gains the columns these rewrites read.
- **Reading the base by table.** When no whole `SELECT` can move to the base (outer joins over a base that inner joins, `FULL`, `RIGHT` or `NATURAL` joins, tables rolled up in separate CTEs, a row read whole), each table reference is replaced by a subquery that gives that table's columns back from the base, one row per key. The model's joins stay, so this shares the source reads and definitions rather than the joins. A table whose unmatched rows the base drops and the model may need keeps its own reference; if every table is one of those, the rewrite is still given and a note says not to use it unless its check finds no violations. Such rewrites do not make a cluster actionable.
- **Columns that are not known.** A table read through a `*`, as a whole row or by a `NATURAL JOIN` while its columns are not known is held by the base as one column with its whole row (`order_row`), used only when no table can be read by its columns. Pass `--schema` to get the columns instead.
- **Unresolved Dataform expressions.** An expression KumoSQL cannot evaluate stands in the SQL as a name (`__sqlx_token_1a2b3c4d__`), the same one in every model that writes it. A note says which expression each name is: put its value there before running the SQL. Such rewrites are not proved.
- **When `rewrite_sql` is `null`.** A matched consumer has none, and no `check_sql`, only when the base holds no column that ties it to any of the consumer's tables and cannot be given one, when the consumer reads a pseudo-column such as `_PARTITIONTIME` of every shared table, or when the prover found the rewrite wrong with nothing taken for granted. A note says which. Where the notes do take something for granted, a difference the prover finds is noted and the rewrite kept.
- **Decisions.** Models that define the same column or join differently are listed under `conflicts` as a decision for the owner, not a rejection. Dates cut from different columns (`DATE(a)`, `DATE(b)`) are competing definitions; one column cut to different periods is only a different grain.
- **Inline, do not share.** CTEs that only list columns of one table appear under `pass_through_ctes`.

## Guarantees

- **Offline only.** Nothing is run against a warehouse and nothing is written. `executed` is always `false`.
- **Unproved means hypothesis.** Every cluster has `hypothesis: true`, and a consumer is `hypothesis` until the prover shows its old query and its rewrite equal without unmet assumptions; it is then `proven`. A proof that rests on assumptions keeps the `hypothesis` label and names them in `notes`. A rewrite the prover refutes is dropped. Run each `check_sql` in your own BigQuery project (zero violations means it passes) before relying on a rewrite.
- **Identifiers and SQL only.** The document names models, tables and columns and prints generated SQL; it holds no warehouse rows.

## Options

| Flag | Meaning |
| --- | --- |
| `--top N` | Most clusters to show (default 20, 1 to 200). `total` counts them before the limit. |
| `--min-models N` | The fewest models that make a cluster (default 2, 2 to 100). |
| `--stand-ins PATH` | A `kumosql/stand-in/v1` contract file or folder (repeatable). Each pair is read as one table. |
| `--no-discover-stand-ins` | Do not use confident discovered stand-ins as hints. Used hints are unverified and noted in `notes`. |
| `--max-seconds N` | Wall-clock budget; past it the result is `partial`. |
| `--timeout-seconds N` | A limit for each proof (default 2). |
| `--repo DIR`, `--compiled FILE`, `--schema FILE` | Read a git revision, a compiled Dataform graph, or a table schema, as in the other project commands. |

## Output fields

`source`, `executed`, `clusters` (each: `id`, `hypothesis`, `score`, `removed`, `models`, `joins`, `expressions`, `base`, `consumers`, `conflicts`), `shown`, `total`, `pass_through_ctes`, `models_analyzed`, `skipped` (why models were left out, by reason), `partial`, `notes` and `evidence`. `base.kind` is `existing` or `new`; `base.sql` is the base with every column to add, or `null` when it cannot be written safely.

## Surfaces

- **CLI:** `kumosql shared-core PROJECT_DIR [flags]`.
- **Library:** `kumosql_api::shared_core`, `kumosql_refactor::shared_core_advice` and `kumosql_analysis::shared_core`.
- **MCP:** `shared_core` (`open_world: false`).
- **Python:** `kumosql.shared_core(project, ...)`.

See also [Suggesting checks to unlock refactors](suggest-tests.md).
