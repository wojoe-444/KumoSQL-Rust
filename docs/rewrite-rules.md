# SQL proofs and rewrites

Use `kumosql::prover::prove_equivalent` for a direct equivalence check and `ProveOptions` for proof limits, optional extended syntax, and declared schema facts. Inspect the returned status and evidence. A conditional proof is valid only under its stated conditions.

`kumosql::prover::smt::prove_equivalent_smt` exposes the constraint-based prover and accepts a timeout and exact-arithmetic options. The optional Z3 and SQLSolver interfaces are under `kumosql::prover::z3` and `kumosql::prover::sqlsolver`.

Use `kumosql::rewrite::apply_rule` for one rule or `apply_rules` for a sequence. The result contains the resulting SQL and the verification of each step. Check `success()` before accepting the output. Use `check_idempotence` to test that a second application leaves the result unchanged.
