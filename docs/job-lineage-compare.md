# Compare a job-lineage table with the repository

Some teams already stage job lineage in a table: one row for each job and each table (and column) it read, with the user and the time. `kumosql job-lineage-compare` reads an export of that table and puts it against the lineage of a Dataform project, in both directions:

- **Reads the repository does not explain**: tables and columns that jobs read and no model of the project reads.
- **Repository edges no job exercised**: table edges (a model reads a source) and column edges (an output column is built from a source column) that no job read inside the window.

It runs on your machine. It reads the project and the files you name, writes nothing, and contacts no service. The output holds no clock time, so the same inputs give the same bytes.

```text
kumosql job-lineage-compare <project-dir> --job-lineage lineage.csv \
    --from 2026-11-01 --to 2026-12-01 [--map FIELD=COLUMN]... [--examples N] [--schema FILE]
```

`--job-lineage` can be repeated. `--from` is inclusive and `--to` exclusive; each is a date or a timestamp. Without them every row counts.

In Rust, use `kumosql::pipeline::job_reads` (`read_job_reads`, `compare_job_reads`) or `kumosql_api::job_lineage_compare`. In Python, `kumosql.job_lineage_compare`.

## The export

Save the staged table as CSV, a JSON array or JSON lines. Parquet is not read: export it as CSV or JSON lines first (for example with your warehouse's export or `bq extract --destination_format=NEWLINE_DELIMITED_JSON`).

One row is one table (or one column of a table) that one job read.

| Field | Default column | Meaning |
| --- | --- | --- |
| `job_id` (required) | `job_id` | The job. Rows with no job id are skipped. |
| `table` (required) | `referenced_table` | The table read: `project.dataset.table` or `dataset.table`, an object with `project_id`, `dataset_id` and `table_id`, or (JSON) an array of either. |
| `column` | `referenced_column` | The column read: text, or (JSON) an array of text. Empty means the table as a whole. Without this column only tables are compared. A struct path (`address.city`) is read as its top-level column. |
| `user` | `user_email` | Who ran the job. Used only to count distinct users. |
| `time` | `creation_time` | When the job ran: RFC 3339, BigQuery's `2026-11-01 06:00:00 UTC` form, or epoch seconds, milliseconds or microseconds. Needed for a window. |
| `destination` | `destination_table` | The table the job wrote. See [How edges are matched](#how-edges-are-matched). |

### The column mapping

The mapping says which export column holds each field. Give it as repeated `--map field=COLUMN`, or as the `mapping` argument of the Python function and `JobReadMapping` in Rust:

```text
kumosql job-lineage-compare . --job-lineage lineage.jsonl \
    --map job_id=id --map table=tbl --map column=cols --map user=who --map time=ts
```

A field you leave out uses its default column. If the file has no such column, an optional field is absent; `job_id` and `table` are then an error. A column you name that the file lacks is always an error, and the message names the column, never a value. Column names match exactly, then ignoring case; a dotted name (`a.b`) reads a nested JSON field.

The mapping and the shape of the rows are documented by `kumosql schema job-lineage-compare`: see `$defs.column_mapping`, `$defs.job_lineage_row` and `$defs.resolved_mapping`. The columns actually read are echoed in `input.mapping`.

Rows that read `INFORMATION_SCHEMA` views or anonymous (underscore-prefixed) datasets are skipped and counted under `input.skipped`, with rows that lack a job id or a table.

## How names are matched

A table name from a job is matched to the project's models and sources: exactly, with the default project dropped, or by a unique trailing match. Names are compared ignoring case. A table the project does not know is shown as the export wrote it. Column names are compared and shown in lower case.

## Reading the result

`unexplained_reads.tables` counts the tables jobs read that no model reads, with `by_kind`:

- `unknown_to_repository`: not a model or source of the project, and read by none of its models.
- `not_read_by_repository`: a model or source that no model reads (a dashboard or an ad hoc query may read it).

`unexplained_reads.columns` counts the columns of tables some model reads that no model reads (`column_not_read_by_repository`). When a model that reads the table could not be traced completely (an unexpanded `SELECT *`, a model that did not parse), its column reads are not known; those columns are counted in `columns_unverifiable` and never reported as findings. Give a `--schema` snapshot so `SELECT *` expands.

`unexercised_edges.tables` and `.columns` give `total`, `exercised` and `unexercised` counts of the project's edges, and examples of the unexercised ones in name order.

Every list holds at most `example_limit` entries (`--examples`, default 10, at most 1000). Counts always cover everything. Findings with the most jobs come first, then name order.

### How edges are matched

Without a `destination` column a job shows only that a source was read, so an edge counts as exercised when its source table (or column) was read by some job in the window (`matching: "by_source"`). With one, the job must also have written the edge's model (`"by_destination"`). A row with no destination matches every model, because it cannot tell.

An edge no job exercised is not proof that it is unused: the window may be short, or the staging table may not cover every job. Choose a window that holds at least one run of every job you care about.

## Privacy

User names are read only to count distinct users (`input.distinct_users`, and `users` per finding). They are never written to the output, to an error, or to debug text. Error messages name columns and files, never row values. The export can still hold table names and job ids, so treat it like the SQL itself.

## Not covered

- Parquet is not read; export as CSV or JSON lines.
- The column mapping is a command-line and API argument; it is not read from `kumosql.yaml`.
- Wildcard tables (`events_*`) are compared by their literal name.
