### New

- **`sql-script --tables`.** Lists the tables that a script reads and writes, how it writes them, and its temporary tables.
- **`warehouse-lineage` says whether it is whole.** `summary.complete` and `summary.gaps` name each job or table that could not be followed, such as a `CALL` without its procedure.
- **Table functions defined outside the project.** `--functions` takes `CREATE TABLE FUNCTION` statements, so lineage and impact follow calls of them.
- **`contracts-withdraw` reports trusted claims.** `trusted_claims` says what each claim named by `--trust-checks` or `--trust-enforcement` did for the contract.

### Changed

- **Error messages name the arguments.** A missing, conflicting or badly typed argument is named, never its value, also for commands that take SQL. A problem in a job manifest names the entry and the key.
- **Rust API.** `sql_script` takes a `tables` flag, and `LineageSummary`, `WithdrawnContract` and `SqlScriptOutput` have new fields.

### Fixed

- **Reads and writes that lineage cannot follow are gaps.** `lineage`, `impact` and the reports built on them called a project complete although a function body read a table (`udf_reads_tables`), a table function had no definition (`table_function_unread`) or an operations file wrote a table (`untraced_operation`).
- **`types` keeps `NOT NULL` for a named column.** `SELECT id` now reports `required` like `SELECT *`, except after an outer join or for a key of `ROLLUP`, `CUBE` or `GROUPING SETS`.
