# Readers outside the project

A Dataform project knows its own models. A change can still break a BI workbook, a scheduled job or an ad hoc query that the project never mentions. Teams often keep usage exports for these readers (workbook data sources, job history with the tables and columns each job read, recorded warehouse readers). KumoSQL reads them in one documented format, `kumosql/usage/v1`, and uses them in `change-report`, `impact`, `reduce` and `untangle`.

Everything runs on your machine. Only the files you name are read, nothing is written, no warehouse is contacted, and no query text is kept or printed.

## The format

```json
{
  "schema": "kumosql/usage/v1",
  "consumers": [
    {
      "consumer": "Weekly sales board",
      "type": "bi_workbook",
      "last_seen": "2026-11-12T00:00:00.000000Z",
      "reads": [
        { "table": "reporting.fct_sales", "columns": ["amount", "region"], "last_seen": "2026-11-12T00:00:00.000000Z", "frequency": 42 },
        { "table": "reporting.dim_region" }
      ]
    }
  ]
}
```

| Field | Meaning |
| --- | --- |
| `consumer` | The workbook, dashboard, job, service account or person. A row that names none is `(unattributed)`. |
| `type` | Lower-case snake case. Known types: `bi_workbook`, `dashboard`, `notebook`, `scheduled_query`, `scheduled_job`, `service_account`, `warehouse_reader`, `other`. Any other value is kept as written. |
| `reads[].table` | The table, as written. Tables match a project model by their last two parts (`dataset.table`), without case and without the project part, so `proj.reporting.fct_sales` and `reporting.fct_sales` are one table. |
| `reads[].columns` | Lower-case columns read, `*` for a star. **Absent means unknown**, and an unknown list counts as possibly reading any column. `[]` means the consumer names no column (a row count). |
| `last_seen` | When the read was last seen; RFC 3339 in UTC when the time could be read, else as exported. A consumer's `last_seen` is the latest of its reads. |
| `reads[].frequency` | Runs, queries or views, as a count. |

`kumosql/usage/v1` is the shape of `kumosql usage`'s output; `kumosql schema usage` prints its JSON Schema. A file of this shape is read as it is.

## What `--usage` accepts

Every `--usage FILE` (repeatable, also the `usage` key of `kumosql.yaml`) is read into the format above:

* **A `kumosql/usage/v1` document.** `schema` and `kumosql_version` may be left out.
* **Flat rows**, as CSV, a JSON array, `{"rows": [...]}` or JSON lines: one row per consumer and table. Columns: `consumer` (also `consumer_name`, `workbook`, `dashboard`, `report`, `notebook`, `job_name`, `user_email`, `principal`, `service_account`, `reader`), `consumer_type` (also `type`, `kind`), `table` (also `table_name`, `referenced_table`, `target`, `model`), `columns` (separated by `;`, `|` or `,` in CSV; a JSON array otherwise; also `columns_read`), `last_seen` (also `last_run`, `last_used`, `creation_time`), `frequency` (also `runs`, `run_count`, `views`, `count`). A row may carry a list of `tables`; with several tables only a column written `table.column` can be attributed, and the others are left unknown.
* **`INFORMATION_SCHEMA.JOBS` exports** (JSON, JSON lines or CSV), or API job resources: one consumer per principal (`user_email`, `principal`, `service_account` or `reader`). Its tables come from `referenced_tables` (an array of `{project_id, dataset_id, table_id}` or strings) and from the query text; its columns come from the query text, read from selects, joins, filters and grouping (a column used only in `ORDER BY` is not found). Each job counts once toward `frequency`, `creation_time` gives `last_seen`. Failed jobs, dry runs and view definitions are left out and counted under `rows.skipped`. The type is `scheduled_query` when the job's `labels` carry a `data_source_id`, `service_account` for a `.gserviceaccount.com` principal, and `warehouse_reader` otherwise; a `consumer_type` column overrides it. A job without query text still counts as reading its `referenced_tables`, with unknown columns.
* **A `kumosql assets` report** (`kumosql/assets/v1`), or a Tableau `.twb`/`.twbx` workbook or a `.ipynb` notebook named directly (scanned in place): one consumer per file, of type `bi_workbook` or `notebook`, with the tables it reads and unknown columns.
* **A flat table usage file** (`table_name,query_count,...`, the file `untangle --usage` always read): its rows become the readers of `(unattributed)` with `query_count` as the frequency.

Several rows or files for one consumer and table merge: columns are united (unknown wins, since one unknown reader may read anything), frequencies add up and the latest time stays. Rows that cannot be used are counted by reason in `rows.skipped` (`failed_job`, `dry_run`, `view_definition`, `no_table`, `no_tables`, `invalid_frequency`, `writes`) and never fail the run. A reader whose frequency is not a count stays, without a frequency, and counts as `invalid_frequency`. Every other command that takes `--usage` prints the same counts as `usage_rows_skipped` when there are any. Look at `no_table` before you act on a `reduce` or `consolidate` proposal: such a row names a reader but no table, so it protects nothing. A malformed file is an input error that names the file and never quotes it.

`kumosql usage FILE...` prints the merged result, which is also the quickest way to check what an export was understood as.

## Where the consumers show up

### `change-report`

```sh
kumosql change-report origin/main HEAD --usage exports/usage.csv --usage exports/jobs.json
```

Each change that reaches a reader outside the project has `external_consumers`: one entry per consumer and table, with `consumer`, `type`, `table`, `columns` (what it reads; absent when unknown), `columns_known`, `last_seen`, `frequency` and the `reason` it is listed:

| `reason` | When |
| --- | --- |
| `table_removed` | The model was removed: every reader of its table. |
| `columns_changed` | The model's text and settings are unchanged but its output moved (an upstream schema changed under a `SELECT *`): the readers of a removed column or of a column whose lineage moved, listed with `affected_columns`, plus readers of `*` and readers whose columns are unknown. Readers whose known columns all avoid the change are not listed. |
| `query_changed` | The model's query or execution settings changed and the rewrite is not proven equivalent: every reader of its table, since any value can change. |
| `downstream_of_change` | A table built on an affected model: its readers, matched by table only (columns are not carried through downstream models). |
| `table_not_in_project` | In the top-level `unmatched_external_consumers`: a consumer reads a table that neither snapshot defines. Such readers are reported, never dropped. |

Added models list no consumers. Without `--usage` the output is unchanged.

### `impact`

```sh
kumosql impact . --table reporting.fct_sales --column amount --usage exports/usage.csv
```

With a column, `column_impact` adds every column built from it and the readers of those columns, each labeled by where it came from (see [targeted lineage and column impact](targeted-lineage.md)).

`external_consumers` lists the readers of the target (by column when the change is to one: those that read it, read `*`, or do not say which columns they read; reason is the change kind) and then the readers of every affected model (`downstream_of_target`, table level). Readers of a table that the project does not have are in `unmatched_external_consumers`. `safe_to_delete` stays `unknown`: an export is a record of readers seen, not of every reader.

### `reduce` and `untangle`

`reduce --usage` keeps every table any consumer reads, as it kept the tables of an assets report; it accepts every form above. `untangle --usage` rolls consumers up as table counters: a workbook's or notebook's frequency (1 when absent) counts as report views, a dashboard's as dashboard views and any other reader's as queries.

### `lineage`

`lineage` follows columns inside one query or compiled graph; readers outside the project are not part of it, so it takes no usage input. Use `impact` for the readers of a column.

## Limits

* A usage export is a record of readers that were seen, not a guarantee that none exist. An empty `external_consumers` is not a proof of safety.
* Columns from query text are a lower bound (see above), and a consumer with several jobs has known columns only if every one of its jobs could be read.
* At most 100,000 rows and 16 MiB per file.
* Two projects' tables with the same `dataset.table` match the same model.
