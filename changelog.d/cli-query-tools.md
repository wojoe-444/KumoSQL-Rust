### New

- **`kumosql optimize` finds a simpler form of a query and proves it.** It merges subqueries and deletes joins, predicates, `DISTINCT` and grouping keys that the prover shows redundant. See [comparing and simplifying queries](docs/cli.md#comparing-and-simplifying-queries).
- **`kumosql difference` says where two queries differ.** It prints a verified predicate that covers every differing row, and a query that counts them. `--save-rule` turns the predicate into a rule for `kumosql reconcile`.
- **`kumosql sample-check` and `kumosql sample-data` work on generated rows.** The first runs two queries and prints a counterexample when they differ. The second prints the rows, and `eval --tables` reads its report.
- **`kumosql prove-backend` asks one named prover.** It covers the constraint prover, congruence, shared SQLX expressions, and a local Z3 or SQLSolver that you installed.
- **`kumosql canonicalize` and `kumosql rewrite-rules`** print a query's canonical form and the rules that `rewrite`, `optimize` and `fix` know.
