### Fixed

- **`shared-core` gives nearly every matched consumer a rewrite and a check.** A consumer none of whose `SELECT`s can move to the base whole (outer joins over an inner-joined base, `FULL`, `RIGHT` or `NATURAL` joins, tables rolled up in separate CTEs, a whole row read as a value) now reads its tables from the base one at a time and keeps its own joins. A note says when the base may lack rows the model needs. Rows whose columns have no name of their own are checked whole.
- **`shared-core` gives a grouped base its missing columns** when it holds the key of a table its consumers read, even if they have a finer grain.
