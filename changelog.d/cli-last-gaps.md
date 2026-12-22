### New

- **`cube-plan --project DIR --from-models`** plans shared cubes for the aggregate models of a project without a request file. `derived` holds the request it made and the models that are no output, with the reason.
- **`plan-refactor` takes `--assume-assertions`, `--data`, `--contracts` and `--now`,** so its proofs can rest on the same facts as those of `apply-plan`.
- **`format` takes `--sqlfluff` and `--check` for SQL given as text or on standard input.**
- **`format` and `fix` take `--include-sql`** to read the `.sql` files of a folder. Without it, `sql_files_not_read` counts them.
- **`baseline update --dry-run`** says what the update would change and writes nothing.
- `rewrite-rules` lists the rules of `format`, and `business-checks` gives the weeks of each fiscal year in `fiscal_years`.

### Fixed

- `script-lineage` traces a column that an `INSERT` leaves out to its `DEFAULT` when the `--schema` file states one. Before, it was traced to `NULL`.
- `script-lineage --jobs` follows a script with several dynamic `EXECUTE IMMEDIATE` statements when the job history has the line that each child job ran at.
