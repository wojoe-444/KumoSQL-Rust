### Changed
- Consolidate the Malloy lexer, structural scanners, and import DFS into `kumosql-pipeline::malloy`, removing the duplicate lexer and re-lexing in `kumosql-analysis::malloy_serving`, `malloy_check`, and `malloy_model`.
- Unify SQL `Expr` -> `Predicate` translation into `kumosql-pipeline::fact_propagation::translate_predicate` (with `allow_arith` supporting `Term::Arith`) and migrate `kumosql-analysis::assertion_facts::predicate`.
- Migrate `git_repo`, `lineage`, `pipeline`, `data_profile`, `join_sql`, and `reconcile` onto canonical `kumosql-core`/`kumosql-sql` helpers, and remove the unused `kumosql-lineage` workspace dependency from `Cargo.toml`.
