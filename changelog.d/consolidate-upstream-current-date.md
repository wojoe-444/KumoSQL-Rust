### Fixed

- **`consolidate --admit execution` reaches calls above the target.** Folding a table that calls `CURRENT_DATE()` (or another function with one value per query run) into a reader that does not call it now proves the fold and lists the shared-value assumption. Without the option, the refusal names the table and the call and points at `--admit execution`, instead of saying that the query structures differ. A table that calls `RAND()` is still refused, and the reason says so.
