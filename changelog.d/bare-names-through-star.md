### Fixed

- **Pass-through `SELECT *` CTEs in joins.** With the table's columns in `--schema`, a column written without a table name is now resolved through `WITH r AS (SELECT * FROM t)` when `r` is joined to another table, so removing such a CTE can be proved.
