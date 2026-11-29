# Check your data

To find out how many rows a CSV has, how often fields are empty, and what values are most common, run a profile.

```sh
kumosql profile-table --file orders.csv --no-save
```

Use `key-check` to see whether an ID is unique before joining two tables. Use `reconcile` to compare two copies of a table by that ID. The comparison reports rows that match, rows whose differences fit a rule you supplied, and rows that still need an explanation.

The [full profiling guide](../docs/data-profiling.md) shows how to run these checks on local files, DuckDB, or BigQuery.
