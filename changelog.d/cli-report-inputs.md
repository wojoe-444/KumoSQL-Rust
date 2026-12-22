### New

- **`repeated-work --jobs FILE`** adds the measured cost of the models that repeat each other's work, with their number of jobs and downstream tables, and lists the most expensive first.
- **`ci-check` shows costs and overlaps.** `--stats`, `--dry-run-bytes`, the rate flags and `--costs` fill the Cost column of its comment, and `--overlaps` lists the tables that already do what a changed model does.
- **`change-report --costs FILE`** takes the cost figures you already have for the changed models.
- **`metric-definition --branches`** describes a column in each branch of the `UNION` it comes from.
- **`serve --target-grain COLUMNS`** states the grain of a target whose SQL does not show it.
- **`checks --identity` and `--table`** return the bad rows by their key, and read a table from the path you give.
- **`business-checks`** returns every check as a Dataform assertion, not only the calendar checks. A `join_match` check takes `identity`, and an `invoice_reconciliation` check takes `amount_types` and answers with `exact_totals`.

### Changed

- **`change-report --overlaps`** also compares a changed model with the tables that the change removes, so a rename shows which table it replaces. Each match has its role, and rollups are listed.
