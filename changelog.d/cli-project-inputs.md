### New

- **`kumosql unused-columns PROJECT`** lists the columns that no model reads. With `--jobs`, the queries of a job history are readers too. Tables that could not be checked are listed with the reason.
- **`--functions PATH`** in `lineage`, `impact` and 12 other commands traces calls of scalar SQL functions defined outside the project through their bodies. Before, that needed the Rust API. The `functions` key of `kumosql.yaml` does the same for every command that loads a project.
- **`kumosql column-docs --docs DIR --column-attributes FILE`** counts documentation kept outside the project.

### Changed

- **`--functions` of `types` and `check`** also takes a folder of `.sql` files or an `INFORMATION_SCHEMA.ROUTINES` export.

### Fixed

- **A column used only in `ORDER BY`** counts as read in lineage. A query can order by a column that it does not return, and that name was treated as unknown.
