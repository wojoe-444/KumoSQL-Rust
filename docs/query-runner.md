# Run a query from Rust

- For local GoogleSQL, build an in-memory `kumosql::eval::Database` and call `evaluate`. See [evaluation and types](gsql-eval.md).
- For a local DuckDB database, use `kumosql::duckdb::DuckDb` with an installed DuckDB 1.0 or newer. This backend translates supported SELECT statements and uses read-only operation with external access disabled.
- For BigQuery, enable the built-in HTTPS transport with `cargo add kumosql@0.2 --features bigquery`. Initialize a `kumosql::bq::ReqwestTransport` and an `Authenticator` for your credentials, then call `dry_run` or `run_bounded_query` with your billing project and optional location.

`run_bounded_query` checks that the statement is read-only, performs a dry run, and enforces the byte and row limits in `BoundedQueryOptions`. The call sends SQL to Google Cloud and the query runs in the project you provided.
