### Fixed

- **Scoped `prove --contracts` loading.** Filter bridged contracts to tables referenced by the queries being proved so unrelated contracts are not evaluated or attached to `applied_facts`, `assumption_details`, `assumption_sql`, or `record.facts`.
- **Uppercase BigQuery `SELECT *` expansion.** Allow ambiguity-safe case-insensitive table lookup during `SELECT *` column expansion and align `SchemaFile`-folded table keys to the query pair's case in `prove`, preserving strict case-sensitive lookup for declared keys and constraints.
- **Data-policy admission for prover assumption notes.** Classify prover-generated declared-key, exact-value comparison, and declared-facts summary notes under `data` in the assumption policy layer (and assess contract-applied facts against the effective schema) so `--admit universal,execution,data` admits them while default policy continues to refuse them.
- **Dataform UDF refs in `ties`.** Accept standalone literal `${ref(...)}` / `${resolve(...)}` UDF calls during tie-determinism analysis without weakening `sqlx::Input::dynamic` for other operations.
- **Deduplicated `contracts-admit` reason codes.** Deduplicate `reason_codes` per excluded decision in `contracts-admit` and proof exclusion summaries while preserving deterministic order.

### New

- **Additional sound `query-containment` rules.** Support `SELECT DISTINCT` within its un-deduplicated bag query, equality-to-positive-`IN`-list implication over uniform non-`NULL` literals (allowing `NULL` list items), and narrow-side `LIMIT` without `OFFSET` within the unlimited base query under both bag and set semantics.
