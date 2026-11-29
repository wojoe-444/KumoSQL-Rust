# Running one read-only query

Save one GoogleSQL `SELECT` in `query.sql`, or pass `-` and pipe the SQL to standard input. `q run` writes one ASCII JSON summary to stdout and saves the rows separately.

## Local files

For a query that reads `orders`, associate the table name with a local file.

```sh
kumosql q run query.sql --file orders=orders.csv --summarize -o rows.json
```

The Rust evaluator runs against the supplied data. Use repeated `--file NAME=FILE` arguments to register multiple tables.

## DuckDB

```sh
kumosql q run query.sql --duckdb shop.duckdb --summarize -o rows.json
```

This backend needs the DuckDB CLI (1.0 or newer) on your path, or a path supplied with `--duckdb-cli` or `KUMOSQL_DUCKDB_CLI`. KumoSQL opens the database read-only and translates supported GoogleSQL from its syntax tree. If a construct has no supported translation, the command names it and refuses the query. Output types and unnamed columns follow DuckDB where the engines differ. With `--dry-run`, DuckDB binds the query without executing it.

## BigQuery

```sh
kumosql q run query.sql --project BILLING_PROJECT --max-bytes 10GB --dry-run
kumosql q run query.sql --project BILLING_PROJECT --max-bytes 10GB --format csv -o rows.csv
```

Supply BigQuery credentials and select a billing project. The command checks the statement, dry-runs it, and enforces the byte cap before executing. `--schema-snapshot FILE` enables checks against saved schema information. `--summarize` adds bounded statistics and a sample to the summary. Use `--max-rows` to bound saved rows.

For scripting, see the [query-specific exit codes](../README.md#exit-codes) and the [complete query runner reference](../README.md#one-query-run).
