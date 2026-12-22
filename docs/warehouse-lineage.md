# Warehouse column lineage from job history

`kumosql::pipeline::lineage_table` turns exports you make yourself into one column-lineage table for a BigQuery warehouse. You get one row per table, writer and column, and one row per table that any loaded SQL reads or writes. Each row says whether its lineage is complete. When it is not, the row lists every reason as a typed code.

It runs on your machine. KumoSQL never contacts BigQuery or any other service. You run the export queries below in your own project, save the results as files, and pass them in. KumoSQL reads only the files you name and writes only the files you name.

1. [Export the job history](#1-export-the-job-history)
2. [Export the warehouse columns](#2-export-the-warehouse-columns)
3. [List the roots](#3-list-the-roots)
4. [Build the table](#4-build-the-table)
5. [Read the rows](#5-read-the-rows)
6. [Large histories and small outputs](#6-large-histories-and-small-outputs)

A runnable example is in `crates/kumosql-pipeline/examples/warehouse_lineage.rs`:

```text
cargo run -p kumosql-pipeline --example warehouse_lineage
cargo run -p kumosql-pipeline --example warehouse_lineage -- --jobs jobs.jsonl --columns columns.csv \
    --root 'my-project.raw.*' --start 2026-11-01 --end 2026-12-01 \
    --columns-out lineage_columns.csv --tables-out lineage_tables.csv
```

## 1. Export the job history

Run this in BigQuery for each region your jobs run in. Choose a window that covers at least one run of every job that builds the tables you care about. A table that no job in the window wrote is reported as `no_writer_in_window`, even if an older job built it.

```sql
SELECT
  job_id,
  parent_job_id,
  project_id,
  creation_time,
  start_time,
  end_time,
  statement_type,
  destination_table,
  query,
  state,
  error_result
FROM `my-project.region-us.INFORMATION_SCHEMA.JOBS`
WHERE creation_time >= TIMESTAMP '2026-11-01'
  AND creation_time <  TIMESTAMP '2026-12-01'
  AND job_type = 'QUERY'
  AND state = 'DONE'
```

Save the result as JSON lines (newline-delimited JSON), a JSON array or CSV. JSON keeps `destination_table` as a record. BigQuery does not export a record to CSV, so for CSV select `FORMAT('%s.%s.%s', destination_table.project_id, destination_table.dataset_id, destination_table.table_id) AS destination_table` instead.

| Column | Used for |
| --- | --- |
| `job_id` | The writer's job id in every row. Runs of one scheduled query are folded into one writer, which keeps the id of the latest run. |
| `parent_job_id` | The child jobs of a script are grouped under the script. When the script's own text hides the work (a `CALL` of an unknown procedure, dynamic SQL), the script is read from its children. |
| `project_id` | The project that unqualified table names in the query resolve to. |
| `creation_time`, `start_time` | The order of runs. `writer_first_run` and `writer_last_run` come from these times. |
| `end_time` | `writer_last_end_time`: when the latest run ended. This identifies the version of the table a row describes. |
| `statement_type` | The statement kind when the SQL cannot show it. `SCRIPT` jobs are read statement by statement. |
| `destination_table` | Where a plain `SELECT` writes (a scheduled query). It is also how the history shows that a job wrote a table even when the query text does not. |
| `query` | The SQL that is read. A job with no text still counts as a writer of its destination, but its lineage is unknown (`no_query_text`). |
| `state`, `error_result` | Failed jobs are left out. Rows whose `error_result` is set are skipped. |

The jobs API resource shape (`jobReference.jobId`, `statistics.endTime`, `configuration.query.query`, …) is read too. Times can be RFC 3339 text, BigQuery's `2026-11-01 06:05:00 UTC` form, or epoch seconds, milliseconds or microseconds.

The `query` column holds your SQL. Treat the export file as you would the SQL itself.

## 2. Export the warehouse columns

The snapshot gives the columns of tables that no loaded SQL defines, such as raw tables and other teams' tables. With it, a `SELECT *` expands, an `INSERT` without a column list maps by position, and a table that no longer exists is reported as `missing`.

```sql
SELECT table_catalog, table_schema, table_name, column_name, ordinal_position, data_type
FROM `my-project.region-us.INFORMATION_SCHEMA.COLUMNS`
```

Save it as CSV, JSON lines or a JSON array. A snapshot covers only the datasets it has rows for. See [Resolve columns against a warehouse schema snapshot](pipeline-analysis.md#resolve-columns-against-a-warehouse-schema-snapshot) for how its columns rank against those of loaded SQL. Set `WarehouseSchema::with_captured_at` so rows can say "expanded from the schema as of …".

## 3. List the roots

Roots are the tables where lineage should end, such as raw landing tables, vendor feeds and tables your team does not build. A trace stops at a root and counts as complete there. An end that is not a root and not declared is a gap. Use exact names or patterns: `*` matches any run of characters, including dots, and `?` matches one character.

```rust
use kumosql::pipeline::RootSet;

let roots = RootSet::from_patterns(["my-project.raw.*", "my-project.vendor_*.*", "partner.shared.orders"]);
```

## 4. Build the table

From files:

```rust
use std::path::Path;
use kumosql::pipeline::{read_lineage_table, HistoryWindow, LineageTableOptions, RootSet};

let options = LineageTableOptions::new()
    .with_roots(RootSet::from_patterns(["my-project.raw.*"]))
    .with_window(HistoryWindow::new("2026-11-01", "2026-12-01"));
let table = read_lineage_table(["jobs.jsonl"], Some(Path::new("columns.csv")), options)?;

table.write_columns_file("lineage_columns.csv")?;
table.write_tables_file("lineage_tables.jsonl")?;
println!("{} of {} rows complete", table.summary.complete_rows, table.summary.column_rows);
```

From inputs you already hold in memory, for example to extend a Dataform project or to pass stored procedures:

```rust
use kumosql::pipeline::job_sql::parse_job_history_str;
use kumosql::pipeline::loader::parse_information_schema_columns_str;
use kumosql::pipeline::{
    load_sqlx_project, HistoryWindow, LineageTableInputs, ProcedureSet, RootSet, RowView, TableFilter,
};

let table = LineageTableInputs::new()
    .with_project(load_sqlx_project("dataform", None)?)
    .with_job_history(parse_job_history_str(&jobs_text, "jobs.jsonl")?)
    .with_warehouse_schema(
        parse_information_schema_columns_str(&columns_text, "columns.csv")?
            .with_captured_at("2026-12-01T00:00:00Z"),
    )
    .with_procedures(ProcedureSet::from_sql([procedures_text.as_str()]))
    .with_roots(RootSet::from_patterns(["my-project.raw.*"]))
    .with_window(HistoryWindow::new("2026-11-01", "2026-12-01"))
    .with_targets(TableFilter::matching(["my-project.mart.*"]))
    .with_rows(RowView::PerWriter)
    .build();
```

If you have already loaded a pipeline, call `LineageTable::from_pipeline(&pipeline, &options)`. `LineageTableInputs::pipeline()` returns the pipeline that `build` uses, so you can ask it other questions as well.

| Option | Default | Meaning |
| --- | --- | --- |
| `roots` | none | Where lineage ends (see above). |
| `window` | unbounded | The `creation_time` range you exported. It names the window in `no_writer_in_window` statuses and `no_producer` gaps, and it adds a `writer_outside_window` note when a writer's end time falls outside it. It does not filter the history. |
| `targets` | every table | Which tables get column rows. Table rows cover the targets and every table that their rows reach. |
| `rows` | `RowView::PerWriter` | `PerWriter`: one row per writer and column. `Union`: one row per column with the lineage of every writer. `Both`: both kinds. |
| `detail_job_ids` | 10 (`DEFAULT_DETAIL_JOB_IDS`) | How many job ids a table's `detail` lists before "and K more". 0 gives the number of jobs only. |
| `chains` | `ChainOutput::Inline` | How column rows write their upstream chain: `Inline`, `Shared` or `Omit` (see [section 6](#6-large-histories-and-small-outputs)). |
| `compact` | `false` | Leave out detail that grows with the graph rather than the targets (see [section 6](#6-large-histories-and-small-outputs)). |

### Writing files

`write_columns(format, writer)` and `write_tables(format, writer)` write to any `std::io::Write` you open. `write_columns_file(path)` and `write_tables_file(path)` create or replace exactly that file and pick the format from its suffix: `.csv` is CSV, `.jsonl` or `.ndjson` is JSON lines, and any other suffix is a JSON array. Nothing else is written. `kumosql warehouse-lineage --columns-out FILE --tables-out FILE` writes the same two files beside its report, and `written` in the report gives the number of rows of each. A target must not be an input file, and its folder must exist. `LineageTable::to_json` returns the whole table with `inputs`, `columns`, `tables` and `summary`.

- **JSON lines** keep nested values nested, so BigQuery can load them into `RECORD` and `REPEATED` columns.
- **CSV** keeps one row per line. Lists and records are JSON text in their cell. A value that is not present is an empty cell. Booleans are `true` or `false`.
- `LineageTable::read_columns_csv`, `read_tables_csv` and `read_json_lines` read the files back.

The rows contain SQL expressions and filter conditions from your jobs. They never contain credentials, and diagnostics never contain SQL text.

## 5. Read the rows

### Column rows (`LineageColumnRow`)

There is one row per table, writer and column. A table with two writers, such as a `CREATE OR REPLACE` job and a later `INSERT` job, gets a separate set of rows for each writer, and each set has that writer's own sources. A writer that only deletes rows has no columns of its own. Its condition appears in the `row_scope` of every other writer. With `RowView::Union`, each column gets one row whose lineage is the union of all writers.

| Column | Type | Meaning |
| --- | --- | --- |
| `table` | string | Table key, `project.dataset.table`. A script's temporary table uses its script-local key, `project._script_<job id>.<name>` (see `job_sql::script_table_key`), never a bare name. |
| `column` | string | The column. |
| `view` | `writer` / `union` | Whether the row has one writer's lineage or the union of all writers. |
| `writer_job_id` | string | Job id of the writer's latest run. For a union row it is empty when the table has more than one writer. For a project model with no job, it is empty. |
| `writer_step` | integer | The writer's step within its job (1-based). |
| `statements` | list of integers | Script statements (1-based) that build the table in this writer: the `CREATE`, then each fill. |
| `statement_kind` | string | `create_table`, `create_view`, `insert`, `merge`, `update`, `select` (a scheduled query's destination), `copy` or `clone`. |
| `writer_last_end_time` | timestamp text | End time of the writer's latest run in the history. This is the version of the table the row describes. |
| `writer_last_run`, `writer_first_run` | timestamp text | Start (or creation) time of the latest and earliest runs. |
| `writer_runs` | integer | How many runs were folded into the writer. |
| `writers_total` | integer | Every known writer of the table, traced or not. |
| `writers_traced` | integer | Writers whose lineage is known. |
| `writers_untraced` | boolean | `writers_traced < writers_total`. The table has writers whose lineage these rows leave out. Each writer row describes that writer only, so this flag alone does not make it incomplete. A union row also gets a `writers_untraced` gap. |
| `lifecycle` | `persistent` / `temporary` / `dropped` | Whether the table outlives its script. A `dropped` table is dropped by a later statement of the same script. |
| `status` | `traced` / `constant` / `unknown` | How the column is built, one hop back. |
| `transform` | string | `passthrough`, `rename`, `computed`, `aggregated`, `windowed`, `literal`, `union` or `unknown`. |
| `expression` | string | The SQL that computes the column, when it could be worked out. |
| `aggregation_keys` | list | The `GROUP BY` keys the value is computed at (`[]` for one aggregate over all rows). Empty when the column is not aggregated. |
| `sources` | list of `{table, column, path?}` | Direct sources, fully qualified. |
| `chain` | list of chain steps | Every column upstream on the way to the ends, nearest first (see below). |
| `ends` | list of ends | Where the lineage ends, and how (see below). |
| `roots_reached` | list of strings | The root tables the lineage reaches. |
| `filters` | list | Row filters (`WHERE`, `JOIN … ON`, `HAVING`, `QUALIFY`, …) of the column's own query and of every step upstream. Each filter has `table`, `kind`, `condition`, `scope`, `effect`, `columns` and `touches`. |
| `filters_unknown` | list of strings | Tables on the way whose filters could not be worked out. |
| `row_scope` | list | The writer's row-scope conditions: `DELETE … WHERE` (in any job), and a `MERGE`'s `ON` condition and `WHEN … THEN DELETE` clauses. |
| `expansions` | list | Every `*` expanded and every `INSERT` mapped by position on the way. Each entry has `model`, `table`, `kind` (`star` / `insert_columns`), `columns`, `origin` (`model`, `script`, `declared`, `snapshot`) and, for `snapshot`, `captured_at`. |
| `complete` | boolean | Every column on the way was traced, and every end is a root or a declared table. |
| `incomplete_kinds` | list of strings | The distinct gap kinds in `incomplete`, sorted. Empty when the row is complete and all its filters are known. |
| `incomplete` | list of gaps | Every gap: `kind`, `reason` (the raw code), `table` and `column` (where it is), `job_id`, and `detail` (what it means here, in words). |

A **chain step** has `depth` (1 = a direct source), `table`, `column`, `field`, `job_id`, `step`, `statements`, `lifecycle`, `status`, `transform`, `expression`, `reason` (why a step is unknown), `sources` (one hop further up) and `filters_unknown`. A table with several writers has one step per writer that writes the column. The chain shows every intermediate table of a script: temporary tables, tables that are built and then dropped, and the job-built tables in between.

An **end** has `table`, `column`, `field` and `end`:

| `end` | Complete | Meaning |
| --- | --- | --- |
| `root` | yes | A table in your roots. |
| `declared` | yes | Declared by the project, and written by nothing loaded. |
| `no_producer` | no | Nothing loaded writes the table, and it is not a root or declared. Its writer is outside the history window, or it is a table you should add to the roots. |
| `writers_untraced` | no | Loaded jobs write it, but none of their writes could be traced. |
| `multiple_writers` | no | Several writers, and none was chosen. |
| `dropped` | no | The table was dropped. |
| `source_table_missing` | no | The snapshot covers its dataset and does not list it, so the table does not exist. |
| `unknown` | no | The column could not be followed further. `reason` says why. |

### Gap kinds

`incomplete[].kind` is one of the [gap kinds](pipeline-analysis.md#why-a-column-is-incomplete). The `reason` field keeps the raw code. `filters_unknown` is listed as a gap, but it does not make a row incomplete.

| Kind | What to do |
| --- | --- |
| `no_producer` | Export a longer window, load the job that builds the table, or add the table to the roots. |
| `source_missing` | A source table no longer exists. Check whether the job is stale. |
| `unexpanded_star`, `insert_columns_unknown`, `unknown_column`, `unresolved` | Supply a snapshot that lists the table, or qualify the column in the SQL. |
| `temporary_table` | A script temporary table was changed in a way the analysis cannot follow. |
| `writers_untraced` | Some writers have no query text, run a `CALL` that was not inlined, or use dynamic SQL. Supply the procedures (`with_procedures`, or [`--procedures`](cli.md#kumosql-lineage---compiled-graph-file---jobs-path) on the command line) or the missing history. |
| `call_not_inlined`, `dynamic_sql` | As above, for the step itself. |
| `opaque_view` | Give the view's definition with [`--views`](cli.md#views-defined-outside-the-project) (`view_definitions` in Rust), or add the view to the roots. |
| `dropped` | The lineage goes through a table that has since been dropped. |
| `unparsed_model`, `unsupported_sql`, `template`, `time_limit`, `cycle`, `multiple_writers`, `filters_unknown`, `other` | See the gap kind table linked above. |

### Table rows (`LineageTableRow`)

Every table that any loaded SQL reads or writes gets a row, and so does every root the lineage reaches. A table has column rows or a status that says why it has none.

| Column | Type | Meaning |
| --- | --- | --- |
| `table` | string | Table key. |
| `status` | string | See the next table. |
| `lifecycle` | string | For a table a loaded job builds: `persistent`, `temporary` or `dropped`. |
| `root`, `root_pattern` | boolean, string | Whether the table matches the roots, and the first pattern it matches. |
| `declared` | boolean | Whether the project declares it. |
| `writers` | list | Every model and job writer, traced or not: `model`, `job_id`, `step`, `statement_kind`, `last_end_time`, `traced`, and `gap` (why an untraced writer is untraced: `no_query_text`, `sql_unread`, `call_not_inlined`, `dynamic_sql`, `not_found_in_sql`, `not_traced`). |
| `writers_total`, `writers_traced` | integers | As in the column rows. |
| `last_end_time` | timestamp text | The latest end time of any writer. |
| `readers` | list of strings | The models that read the table (the first `detail_job_ids` of them in a compact table). |
| `readers_total` | integer | How many models read the table. Present only when `readers` is cut short (`compact`). |
| `column_rows`, `complete_rows` | integers | How many column rows the table has, and how many of them are complete. |
| `notes` | list of strings | Codes behind the status (`source_table_missing`, `job_writer_missing`, `dropped`, …), plus `writers_untraced` and `writer_outside_window`. |
| `detail` | string | The status in words, with the job ids (at most `detail_job_ids` of them, then "and K more") and the window. |

| `status` | Meaning |
| --- | --- |
| `root` | Matches the roots. Lineage is meant to end here. Its writers are still listed. |
| `dropped` | Built and then dropped by a loaded script. Its lineage is kept. |
| `temporary` | A script temporary table, gone when the script ends. Its lineage is kept. |
| `produced` | A model or a traced job writer writes it. |
| `missing` | The snapshot shows the table does not exist. |
| `writers_untraced` | Loaded jobs write it, but none of their writes could be traced. |
| `multiple_writers` | Several writers, and none was chosen. |
| `opaque_view` | A view whose definition is not loaded (see [`--views`](cli.md#views-defined-outside-the-project)). |
| `declared` | Declared by the project. No loaded job wrote it. |
| `no_writer_in_window` | Referenced, but no loaded job wrote it in the window, and it is not a root or declared. |

### Summary (`LineageSummary`)

`column_rows`, `complete_rows`, `incomplete_rows`, `rows_by_kind` (rows that have each gap kind), `tables`, `tables_with_rows` and `tables_by_status`. `gaps` lists what was loaded and could not be followed, each with its `asset` (a table, job or file) and `code`, for example `job_call_not_inlined` for a `CALL` without its procedure. Such a gap can hide whole rows, so `complete` is true only when every column row is complete and `gaps` is empty. `LineageTable::inputs` records what the table was built from: the job-history sources, the number of jobs, the window, the roots, the targets, and the snapshot's source and capture time.

## 6. Large histories and small outputs

A job history of hundreds of thousands of jobs is mostly repeats of a few thousand scheduled queries. KumoSQL keeps memory in proportion to the distinct queries, not to the jobs, and lets you cut the output down to the tables you care about.

**Streaming read.** `read_job_history` (and `LineageTableInputs::read_job_history`, `--jobs`) reads a JSON-lines, CSV or JSON-array file one record at a time and never holds the file. The array is streamed too, record by record. The file is read twice: the first pass only notes which job ids are parents of script jobs. Nothing is written, and the file is not changed. `parse_job_history_str` does the same over text you already hold.

**Folding as rows arrive.** A plain job folds on arrival into one writer per destination and normalized SQL (literals, layout and letter case set aside). Each writer keeps the run with the latest start (or creation) time, ties broken by end time and then job id, so the result does not depend on the order of the rows. It keeps that run's job id, text and end time, the number of runs (`writer_runs`) and the first run's time. The rows of a script (a parent and its child jobs) are held until the end of the file, because a script is read from its children, and are folded when it is read; their query text is shared between rows that repeat it. Jobs with no text fold by the tables they wrote.

**Targets.** With `targets`, only the targets and the tables upstream of them are column-traced. The table graph stays whole, so a table's `readers` and `writers` do not change, and every row is the row the full table has for that table. Only the work is skipped. A table that is not a target has no column rows, so its `column_rows` is 0, as before.

**Output size.**

| Option | CLI | Python | Effect |
| --- | --- | --- | --- |
| `chains` | `--chains inline\|shared\|omit` | `chains=` | `inline` (default): each column row carries its whole upstream `chain`. `shared`: each distinct step is written once in the top-level `chain_steps` (numbered by `id`), and a row lists `chain_refs` (`step`, `depth`) instead. `omit`: no chains; `sources` and `ends` are still given. |
| `compact` | `--compact` | `compact=True` | No inline chains (unless `shared`), no column lists in `*` expansions, and at most `detail_job_ids` writers and readers per table row (`writers_total` and `readers_total` give the counts). |
| `detail_job_ids` | `--detail-job-ids N` | `detail_job_ids=` | The job ids a table's `detail` lists. |
| format | `--format json\|jsonl` | `format=` | `json` (default): one document. `jsonl`: one record per line. |

The default document is unchanged, apart from the job ids in a table's `detail` being capped. A few targets with `--compact` give a small output however large the history is.

**JSON-lines records.** `LineageTable::write_records` (CLI `--format jsonl`, Python `format="jsonl"`, which returns a list of dicts) writes one JSON object per line, in a fixed order: a `header` (`schema` `kumosql/warehouse-lineage-records/v1`, `kumosql_version`), `inputs`, `summary`, one `table` record per table row, one `column` record per column row, then one `chain_step` record per shared chain step. Each record is `{"record": <kind>, ...}` with the fields of the row in the document. The same inputs give the same bytes. The shapes are in `schemas/v1/records/warehouse-lineage-records.schema.json`. `--pretty` does not apply.

```text
kumosql warehouse-lineage --jobs jobs.jsonl --root 'my-project.raw.*' \
    --target 'my-project.mart.sales' --compact --format jsonl > sales.jsonl
```

`cargo test -p kumosql-pipeline --release --test lineage_scale_memory -- --ignored --nocapture` reads and folds 200,000 generated jobs (2,000 distinct queries, each run 100 times) and prints the time and the peak heap use of each step.

## Limitations

- **The window is all the analysis sees.** If a table's builder did not run in the window, the table is `no_writer_in_window`, and lineage through it stops with a `no_producer` gap. Export a longer window or add the table to the roots.
- **One version per writer.** Runs of one scheduled query fold into one writer. The row describes the SQL of the latest run, and `writer_runs` counts the runs. Earlier runs with different SQL are not separate rows. `writer_last_end_time` is the end of the latest run in the history, not of every run.
- **Snapshot time differs from job time.** A snapshot shows the schema when you exported it. A script's own `CREATE` wins over it. `expansions[].captured_at` shows when the snapshot was taken.
- **Untraced writers.** A job with no query text, a `CALL` of a procedure that you did not supply, or `EXECUTE IMMEDIATE` of SQL built at run time is still counted as a writer. Its lineage is missing, so `writers_untraced` is true for the table.
- **Temporary tables whose columns cannot be listed.** A temporary table built with `SELECT *` from a table whose columns nothing lists stays inside the SQL of the step that reads it. Its columns are still followed by name, but it has no chain step of its own. The columns can come from the snapshot, a `CREATE TABLE t (…)`, the declared schema, or a loaded job step that builds the table with `CREATE … AS SELECT`, a scheduled query or a copy. The `job_temp_table_inlined` diagnostic names these tables.
- **Row scope applies to the whole table.** A `DELETE` job's condition applies to the rows of every writer. KumoSQL does not know which runs the delete followed.
- **Size.** Upstream lineage is worked out once per column and shared by every row that reads it. Run time grows with the number of tables and the length of their chains. A synthetic history of 20,000 tables builds in seconds in a release build. Each row lists its whole upstream chain by default, so very deep chains make large rows: use `TableFilter` to emit only the tables you need, and `chains` and `compact` (see [section 6](#6-large-histories-and-small-outputs)) to shrink what is written. Memory while reading follows the distinct writers, except for scripts, whose rows are held until the end of the file.
- **The latest run is the latest start.** A writer keeps the run that started last, not the one that ended last; a run that started earlier and ended later is counted but not kept.
