# Dataform repositories and lineage

Use `pipeline-report` on a Dataform checkout, a directory of SQL files, or the JSON output of `dataform compile --json`. The report includes dependency order, column lineage, reads and writes, dead columns, duplicate query patterns, and gaps in coverage.

```sh
kumosql pipeline-report path/to/dataform --source-schema schemas.json -o report.json
kumosql pipeline-report path/to/dataform --assess drop_column --target p.d.orders.customer_id
```

A source schema can be a JSON or YAML mapping from table name to column names and types. For example, `{"p.d.orders":{"customer_id":"INT64"}}` allows the analyzer to resolve the declared source column. Review the impact report alongside coverage gaps and outside consumers before changing a column.

## Load Git and scheduled jobs

Pass a local checkout for offline analysis. Use `--git URL --branch BRANCH` in place of the local path when KumoSQL should fetch a repository with local Git. Add `--refresh` to refresh its cached snapshot.

```sh
kumosql pipeline-report path/to/dataform --job-sql path/to/jobs --boundary boundary.yaml -o report.json
```

`--job-sql` takes a BigQuery job-history export or a directory of scheduled-job SQL with a `jobs.yaml` manifest. This extends a trace from declared tables into the job steps that write them. A boundary file describes producers and consumers outside the repository. Known views whose definitions are absent end a trace as `opaque_view`. When you explicitly enable warehouse access with `--fetch-schema`, the report can incorporate fetched view definitions.

## Check project definitions

| Task | Command |
| --- | --- |
| Check Malloy keys, joins, and fields against project evidence | `kumosql check-malloy semantic/ --project path/to/dataform` |
| Find terms defined differently across models | `kumosql definition-conflicts --project path/to/dataform` |
| Preview a bulk change to SQLX configuration | `kumosql sqlx-config edit path/to/dataform --command-file edit.txt` |
| Read production workflow schedules from a saved listing | `kumosql workflow-configs REPO_URL --from-json workflows.json` |

For the config edit, put a command such as `tags += "finance" where type in (table, view)` in `edit.txt`. Use `--plan FILE` to save the proposed edits and `--apply --plan FILE` to apply them after review. The plan checks each file against its original hash.

See the [pipeline command reference](../README.md#pipelines-and-change-reports), the [project tools reference](../README.md#project-files), and the [scheduled job fixture](../crates/kumosql-pipeline/tests/fixtures/job_lineage/README.md).
