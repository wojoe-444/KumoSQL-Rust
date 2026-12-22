### Fixed

- **`model-reuse` shows a proof it may not apply.** A `proven_not_admitted` result now carries `unproven`: the candidate SQL, each missing premise with the `--admit` category that grants it, and a query that counts the rows that differ. `sql` stays null.
