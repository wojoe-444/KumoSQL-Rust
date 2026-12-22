### New

- **`--results` reads what a warehouse returned for a printed query.** `profile-sql`, `key-check-sql` and `reconcile-sql` write queries for you to run, and nothing could read their rows. `data-profile`, `key-check`, `reconcile` and `rules-check` now take `--results FILE --schema FILE` and print the same document as for local rows. A file that does not fit the query, or that was cut off, is refused. In Rust: `kumosql_analysis::saved_results`.

### Changed

- **Rust API.** `LocalTables` has the fields `results` and `schema`, and `DataProfileArgs` has `approximate`.
