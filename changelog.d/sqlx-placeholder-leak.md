### Fixed

- **Reports no longer print internal placeholders.** `table-profile`, `transforms`, `untangle`, `duplicates`, `repeated-work`, `metric-definition`, `metrics consistency`, `metric-diff`, `metric-candidates`, `overlap` and `rollups` showed `__sqlx_token_000__` as a table or value where a `${...}` expression could not be evaluated. They now show the expression as written and mark it unresolved.
- **Different masked expressions are no longer read as one table.** Placeholders were numbered by position, so `${helpers.source("orders")}` in one model and `${helpers.source("users")}` in another could be reported as duplicates. A placeholder now follows the expression, which changes the fingerprints of findings that hold one, once.
