# Data profiling and reconciliation

Profile a table to learn its shape, check whether a key is unique, and compare two versions by key.

```sh
kumosql profile-table --file orders.csv --format json --no-save
kumosql key-check orders --key order_id --file orders=orders.csv
kumosql reconcile --left old --right new --key order_id --file old=old.csv --file new=new.csv
```

A profile reports row count, NULL and distinct counts, value ranges, quantiles, and top values where applicable. Omit `--no-save` to save the profile for reuse. `profile-mcp` serves saved profiles as read-only resources. For join checks, add `--join OTHER` and, when column names differ, `--on LEFT=RIGHT`.

Reconciliation classifies rows as matching, explained by a named rule, or unexplained. It also reports keys present on only one side. Use float tolerances or a reviewed crosswalk where the data warrants it. Supply `--rules FILE` to explain differences you expect and run `rules check` against current data to see when those rules stop matching or grow beyond their thresholds.

The same commands accept a BigQuery billing project with `--project` or a local DuckDB database with `--duckdb`. The DuckDB backend uses the optional command-line program described in the [query runner guide](query-runner.md#duckdb). Use `--max-bytes` with BigQuery to set a budget. Use the [data command reference](../README.md#data-profiles-and-reconciliation) for sampling, options for comparing values, and exit codes.
