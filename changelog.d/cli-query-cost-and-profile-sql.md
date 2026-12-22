### New

- **`query-cost` prices one query before it runs.** It estimates bytes, slot time and money from saved table sizes or a saved dry run, and `--max-bytes` fails when the query reads more. It never contacts BigQuery.
- **`profile-sql` writes the queries of `data-profile` for a warehouse table.** It reads the columns from a schema file, and nothing is run.

### Fixed

- **`key-check-sql` and `reconcile-sql` keep the case of a table name.** They wrote it in lower case, and BigQuery then did not find a table such as `Shop.Orders`.
- **A view is no longer free in cost estimates.** The size of 0 that `bq show` gives for a view or an external table now counts as missing.
