### New

- **`kumosql data-profile`, `key-check`, `reconcile` and `rules-check` run on local rows.** They read CSV, TSV, JSON and JSON lines files in memory, or the tables of a DuckDB database with `--duckdb`. Until now the command line could only print the SQL of a reconciliation or a key check, and nothing it had could make the profiles that `containment` reads. See [checks on local rows](docs/cli.md#checks-on-local-rows).
- **`kumosql compare-outputs` reads the results of `fingerprint-sql`.** It says which tables match and which columns look like load times. `fingerprint-sql` gains `--ignore-column` to leave those out and `--model` to compare only some tables of a project.
- **`kumosql audit-columns` finds load-time columns** from two or more snapshots of one table.

### Fixed

- **A JSON data file with a byte order mark is read.** `LocalExecutor::load_file` and `load_text` refused it. `data_profile::read_rows` and `parse_rows` return the rows without loading a table.
