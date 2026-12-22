### Fixed

- **Every check reads every clause.** Static checks (`check`) and duplicate detection (`duplicates`) now share one walk of a query, so a finding or a CTE read inside a `WINDOW` clause, `ROLLUP` or another nested position is no longer missed.
- **Join shortcuts no longer overflow the stack.** A `column_agreement` contract proof (`prove --contracts`) crashed on an array, struct or subscript, and missed reference columns inside `IN UNNEST`, `HAVING MAX` and `INTERVAL`.
