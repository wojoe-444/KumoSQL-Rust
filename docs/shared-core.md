# Finding shared cores

`kumosql shared-core` answers one offline question: **which models write the same joins and derived columns again, and what one base could they read instead?**

```sh
kumosql shared-core PROJECT_DIR --schema schema.json
```

The command returns a `kumosql/shared-core/v1` document (`kumosql schema shared-core`). It traces every model through CTEs, subqueries, in-repo models and stand-in hints down to base columns, groups the models that repeat join edges and derived expressions, and proposes per group an existing model as the base, or a new unfiltered core when none fits.

## What a cluster says

- **Residuals never block.** Filters, date ranges, grain and extra columns do not keep models apart. They are what each consumer keeps on top of the base (`consumers[].residual`).
- **Ranking.** Clusters rank by repeated logic removed (`score`): joins weigh 3, CASE expressions 3 to 8 by branches, other derived expressions 1. `removed` counts each kind.
- **Rewrites and checks.** Each consumer carries `rewrite_sql` (the model as a thin query over the base) and `check_sql`. The check compares the rewrite with that model's own old query. It never compares consumers with each other. `expect` is `violations = 0`.
- **Joined rollups stay.** A joined subquery that groups, ranks or filters its table is kept as a derived table: the consumer joins it to the base.
- **Decisions.** Models that define the same column or join differently are listed under `conflicts` as a decision for the owner, not a rejection.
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
