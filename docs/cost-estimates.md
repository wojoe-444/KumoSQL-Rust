# Cost estimates

`change-report`, `ci-check`, `untangle` and `cube-plan` can say how many bytes a model or a plan scans, how much
slot time that is and what it costs. `query-cost` says it for [one query](#one-query). `reduce` and `minimize` report the bytes that each move saves or adds. Every figure comes from files you give: nothing here runs a
query, runs a dry run or contacts BigQuery.

For what jobs did cost, use [`model-costs`](cli.md#job-history-reports). It prices a saved job history. `repeated-work --jobs` does the same for the models that repeat each other's work.

```sh
kumosql change-report main HEAD --stats orders.json --stats partitions.csv --usd-per-tb 6.25
kumosql untangle . --stats table_storage.csv --dry-run-bytes dry_runs.csv --slot-ms-per-gb 1500
kumosql cube-plan plan.json --stats table_storage.csv --stats key_profiles.csv
kumosql query-cost - --stats table_storage.csv --max-bytes 50000000000 < draft.sql
```

## Fields

Each estimate has three fields, `bytes`, `slot_ms` and `money`. A field is one of:

```json
{"value": 2000000000, "source": "stats", "basis": "sum over 1 table read(s) from statistics, 1 pruned by partition; upper bound"}
{"missing": "table statistics for acme.shop.orders: pass a stats export (bq show --format=json, INFORMATION_SCHEMA.TABLE_STORAGE or PARTITIONS)"}
```

A field is never a bare `null`. `source` says where the figure came from:

| `source` | Meaning |
| --- | --- |
| `stats` | read from a statistics export |
| `dry_run` | read from a dry-run file |
| `estimate` | computed from other figures and a rate (slot time, money), or sized from row counts (a cube read in `cube-plan`) |

`missing` names every input that would settle the field, for example the table whose statistics are
absent and the rate that is not set. Slot time is `bytes / 2^30 * slot_ms_per_gb`. Money is
`bytes / 2^40 * usd_per_tb`; with no `usd_per_tb`, it is `slot_ms / 3 600 000 * usd_per_slot_hour`.
A GB is 2^30 bytes and a TB is 2^40 bytes, as BigQuery bills them.

## Inputs

**Statistics** (`--stats FILE`, repeatable, input format `cost-stats`). All files are read together;
a table named with and without its project and dataset is one table. Accepted shapes, as CSV, a JSON
array, an object that wraps an array (`tables`, `rows`, `partitions`) or JSON lines:

- `bq show --format=json` output: `tableReference`, `numBytes`, `numRows`, `timePartitioning.field`,
  `clustering.fields`. A size of 0 on a view or an external table counts as missing.
- `INFORMATION_SCHEMA.TABLE_STORAGE` rows: `table_schema`, `table_name`, `total_rows`,
  `total_logical_bytes` (or `active_logical_bytes` plus `long_term_logical_bytes`). `TABLES` exports
  with a row count and a byte column work the same.
- `INFORMATION_SCHEMA.PARTITIONS` rows: the same columns plus `partition_id` (`YYYY`, `YYYYMM`,
  `YYYYMMDD` or `YYYYMMDDHH`).
- Key profiles from `APPROX_COUNT_DISTINCT`: rows of `table_name`, `column_name` and
  `approx_count_distinct` (also `distinct` and `ndv`), or `{"shop.orders": {"customer_id": 900}}`.

**Dry-run bytes** (`--dry-run-bytes FILE`, input format `dry-run-bytes`): rows of `key` (also
`action`, `model`) or `sql_hash`, and `bytes` (also `total_bytes_processed`), as CSV, JSON rows or an
object `{"shop.orders": 1234}`. `sql_hash` is the SHA-256 in lower-case hex of the query with each run
of whitespace collapsed to one space (`kumosql_analysis::cost::sql_hash`). A matching entry replaces
the estimate from statistics and is reported as `dry_run`. Run the dry runs yourself, for example
`bq query --dry_run`; KumoSQL only reads their results.

**Rates** (`--slot-ms-per-gb`, `--usd-per-tb`, `--usd-per-slot-hour`, or `cost_rates` in
[`kumosql.yaml`](config.md)): measured by you from your own job history. A flag wins over the file,
rate by rate. With no statistics, a rate alone still adds cost fields, and each names the
statistics it lacks. A bad file is an input error that names the file, never its contents.

## What the bytes mean

The bytes of a query are the sum of the logical bytes of each table it reads, once per read (a table
joined twice counts twice; CTEs are not tables). This is an **upper bound**: the exports give no
per-column sizes, so column pruning is not subtracted and the basis says "upper bound".

**Partition pruning.** When a read filters the table's partition column with literal date bounds
(`=`, `<`, `<=`, `>`, `>=`, `BETWEEN`, `IN`, over a `DATE`, `TIMESTAMP` or `DATETIME` literal, a date
string, `DATE('...')` or a cast of one) and partition-level statistics were given, only the
matching partitions count: `reads[].partitions` shows `matched` of `total`. A timestamp bound counts
its whole day, which only widens the range. The partition column is the one the export names
(`timePartitioning.field`), the `partitionBy` column of a model of the project, or for an
ingestion-time table `_PARTITIONDATE` / `_PARTITIONTIME`. A partition that is not a date
(`__NULL__`, `__UNPARTITIONED__`, an integer range) is always counted. Without partition-level
statistics, or without a literal bound (`CURRENT_DATE()`, a variable, a column), the whole table
counts, and the read's `note` says why. Only a top-level `AND` of the `WHERE` clause is read.
Integer-range partitioning is not pruned.

**Clustering.** A filter on a clustering column never reduces the estimate, and the `note` says so:
block pruning is not visible in any export, so no reduction is claimed.

## Where it appears

| Command | Member | Content |
| --- | --- | --- |
| `change-report` | `changes[].cost_estimate` | `before` and `after` of each changed model. An added model has no `before`, a removed one no `after`, and each says so in `missing`. The caller-supplied `cost` member is unchanged. |
| `untangle` | `model_costs`, `compare_model_costs` | one estimate per model, by model key, beside the unchanged score report. |
| `cube-plan` | `cost_estimate`, `stats_applied` | the plan's `naive` and `planned` estimates and `bytes_saved`. Row counts and distinct counts the request leaves out are filled from statistics (`stats_applied` lists them); a figure the request declares is never overwritten. |

| `query-cost` | the document | `bytes`, `slot_ms`, `money` and `reads` of the query. |

For `cube-plan`, bytes count reads of base tables and of the shared cubes the plan builds. A cube
that is not a table with statistics is sized as its estimated rows times the average row bytes of
its fact table, an `estimate` that overstates (the cube is narrower). Bytes written to materialize
a cube are not counted.

`reduce` and `minimize` take the same `--stats` and `--dry-run-bytes` files. The axes of each move and
of the whole search then include `scan_bytes`, the estimated bytes the queries read
([axes](cli.md#reduce-axes-ranking-and-refusal)). The axis is absent unless
every table the queries read has statistics or a dry-run entry.

## One query

`kumosql query-cost [SQL]` estimates the cost of one query before you run it. It needs `--stats` or
`--dry-run-bytes`, and it never contacts BigQuery.

- `--max-bytes N` ends with exit status 3 when the query reads more than N bytes, or when the bytes
  are not known.
- `--schema FILE` says how the tables are partitioned, for [partition pruning](#what-the-bytes-mean).
- `--project DIR` reads `ref()` as a table of a Dataform project and uses the partitioning of its
  models. `--self-table` says what `${self()}` stands for.
- `sql_hash` is the key of the query in a dry-run file. With an entry for it, the answer is the bytes
  of your dry run.
- The size of a view is not in the statistics. To estimate a query over a view, put the query of the
  view in its place.

## From Rust and Python

`kumosql_analysis::cost` holds the parsers, `CostContext::estimate_query` and
`CostContext::estimate_model`, and the field types. `kumosql_api::CostOptions` is the request
member (`Request::ChangeReport { cost, .. }`, `Request::CubePlan { cost, .. }`,
`UntangleOptions { cost, .. }`, `QueryCostArgs { cost, .. }`). Python takes `stats`, `dry_run_bytes`, `slot_ms_per_gb`,
`usd_per_tb` and `usd_per_slot_hour` in `kumosql.change_report`, `kumosql.untangle` and
`kumosql.cube_plan`; Python does not read `kumosql.yaml`, so pass the rates yourself.
