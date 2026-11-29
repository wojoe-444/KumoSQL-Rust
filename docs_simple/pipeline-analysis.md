# Follow your data

A pipeline report shows which tables read from other tables and where their columns come from. Give KumoSQL a local copy of your project.

```sh
kumosql pipeline-report path/to/project -o report.json
```

Before dropping a column, ask for an impact report with `--assess drop_column --target PROJECT.DATASET.TABLE.COLUMN`. Check which readers the report found and where the trace ends. Other repositories and scheduled jobs may use the same data. You can supply job SQL and a list of outside readers to extend the report.

See the [full pipeline guide](../docs/pipeline-analysis.md) for these inputs and the [change reports guide](../docs/cost-and-change-reports.md) to compare two project versions.
