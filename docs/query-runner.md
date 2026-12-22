# Run a query from Rust

- For local GoogleSQL, build an in-memory `kumosql::eval::Database` and call `evaluate`. See [evaluation and types](gsql-eval.md). On the command line, use `kumosql eval`.
- For a local DuckDB database, use `kumosql::duckdb::DuckDb` with an installed DuckDB 1.0 or newer. This backend translates supported SELECT statements and uses read-only operation with external access disabled. On the command line, `kumosql translate-duckdb` prints the translated query.
- For BigQuery, enable the built-in HTTPS transport with `cargo add kumosql@0.3 --features bigquery`. Initialize a `kumosql::bq::ReqwestTransport` and an `Authenticator` for your credentials, then call `dry_run` or `run_bounded_query` with your billing project and optional location.

KumoSQL exchanges OAuth credentials at `https://oauth2.googleapis.com/token`, and the built-in transport disables redirects. If you need custom HTTP settings such as a proxy or TLS certificates for OAuth, supply them through `ReqwestTransport::with_client_builder`.

`run_bounded_query` checks that the statement is read-only, performs a dry run, and enforces the byte and row limits in `BoundedQueryOptions`. The call sends SQL to Google Cloud and the query runs in the project you provided.
