### Fixed

- **Near duplicates say why nothing can be shared.** `duplicates` and `shared-models --near-duplicates` called every cluster without a suggestion `mixed`, with a message saying more than columns, filters and constants differ, even when only columns or filters did. The `kind` now names the difference (`conflicting_columns`, `distinct_rows`, `grouped_filters`, `unabsorbable_filters` or `mixed`) and `reason` states it, naming the clauses for a mixed cluster.

### New

- **Shared models for one column name with two definitions.** `shared-models --near-duplicates` keeps both definitions under generated names and each caller selects its own back. A group that is not proven now offers `candidate_shared_sql`, `candidate_sql` and a `check_sql` per caller instead of no SQL.
