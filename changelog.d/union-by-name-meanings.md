### Fixed

- **`UNION ... BY NAME` columns have meanings.** The table profile and metric definitions now read `BY NAME` and `CORRESPONDING` set operations (`INNER`, `LEFT`, `FULL`, `ON`/`BY` lists) column by column, matched by name without regard to case, and write `NULL` where a branch lacks the column. One that BigQuery rejects stays unknown (`by_name_set_operation`).
- **Pass-through and unnamed union columns keep every branch.** A column selected through a CTE or subquery no longer loses a `NULL` or constant `UNION` branch, and a positional branch with unaliased expressions is read by position.

### New

- **One metric definition per `UNION` branch.** `kumosql_analysis::metrics::union_branch_metric_definitions` returns a column's definition once for each branch of the union it is selected from.
