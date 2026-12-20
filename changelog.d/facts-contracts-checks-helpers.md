### Changed
- Add `PredicateSqlFormat` and `Predicate::render_sql` (with `Term::Arith` support) in `kumosql-facts`, and migrate `kumosql-checks` and `kumosql-contracts` to eliminate duplicate predicate renderers and column walkers.
- Migrate `kumosql-prover` (`children_mut`, `statement_query`, `fingerprint`, `union_rules`) and `kumosql-refactor` (`write_json_atomic`, `glob_match`, `sha256_hex`, `short_digest`) onto canonical `kumosql-core` and `kumosql-sql` primitives.
