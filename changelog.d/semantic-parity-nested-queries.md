### Fixed

- **`semantic-parity` no longer calls equal nested queries broken.** Filters, grain and formulas inside CTEs and `FROM` subqueries are compared, and a pair the prover proves equal is never `broken`.

### Changed

- **`semantic-parity` says `broken` only for a demonstrated difference.** A `counterexample` is included when the prover finds one. A suspected difference that nothing demonstrates is the new status `unproven`, with the findings kept in `breaks` and `reconciliation_sql` to settle it; `unknown` reports for two single queries now carry that SQL too. Rust callers that match `ParityStatus` exhaustively or build a `ParityReport` need the new variant and the `counterexample` field.
