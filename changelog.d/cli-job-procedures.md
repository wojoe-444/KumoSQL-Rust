### New

- **`--procedures PATH`** in `kumosql lineage`, `impact` and `warehouse-lineage` gives the stored procedures that jobs call: `.sql` files or folders with their `CREATE PROCEDURE` statements, or an `INFORMATION_SCHEMA.ROUTINES` export. A table that a job writes only through `CALL` is then traced to its sources. Before, that needed the Rust API.
