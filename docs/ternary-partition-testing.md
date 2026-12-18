# Ternary logic partitioning and unsafe rewrite tests

This suite brings back the SQLancer-style techniques of the [archived fuzzing suite](upstream/docs/evals/fuzzing.md) as offline Rust tests (issue #308). It uses seeded synthetic tables and predicates. `kumosql-eval` is the only engine. The suite checks `kumosql-prover` and the verified rewrites of `kumosql-rewrite` against that engine. A matching run is test evidence only, never a proof.

```sh
# Bounded offline smoke suite and controls (about 20 s in a debug build)
cargo test -p kumosql-rewrite --test ternary_partition -j 2

# Opt-in extended run: 3,000 cases by default
cargo test -p kumosql-rewrite --test ternary_partition -j 2 extended_ternary_partition_run -- --ignored --exact --nocapture
```

The code lives in `crates/kumosql-rewrite/tests/ternary_partition.rs` and its support module, `crates/kumosql-rewrite/tests/ternary_partition/`. The suite adds no dependencies and leaves production code and shared test files unchanged. It does not use the proof-challenge harness of #303.

## Lean checks

Run `python3 -ISB experiments/check_lean.py` with Lean 4.24.0 on PATH.
[Ternary.lean](../experiments/sql-foundations/behavior/Ternary.lean)
proves the partition identity for arbitrary finite bags with total
deterministic predicates. It also proves exactly how many occurrences
the unsafe comparison inversion loses to NaN. The runner separately
checks concrete outputs from `lean_partition_replay` using the generators
and rewrites in this suite. See the [coverage and assumptions](../experiments/sql-foundations/behavior/README.md#predicates-and-ternary-partitions).

## The identity

Let `P` be a deterministic predicate that raises no error. Then `Q` returns the same bag as the following query, duplicates included:

```sql
Q WHERE P UNION ALL Q WHERE NOT (P) UNION ALL Q WHERE (P) IS NULL
```

Three variants are checked:

* `where`: the plain bag.
* `distinct`: `SELECT DISTINCT` against the three branches joined by `UNION DISTINCT`.
* `count`: `COUNT(*)` against the `SUM` of the three branch counts.

`Q` reads `t`, or `t LEFT JOIN u ON t.i = u.k` to add padded NULL rows and fan-out duplicates. Both sides run in `kumosql_eval`. Their bags are compared exactly by GROUP BY key and column type. INT64, FLOAT64 and NUMERIC stay distinct, NaN equals NaN and multiplicity counts.

## Generated inputs

Everything follows from one `u64` case seed (`Rng::case_seed(suite_seed, index)`). A case therefore replays without the cases before it.

* **Tables.** `t(i, j INT64, f FLOAT64, n NUMERIC, s STRING, d DATE, b BOOL)` and `u(k INT64, v STRING)`. Each column draws from a finite pool, simplest value first:
  * INT64 limits and 2^53 + 1.
  * FLOAT64 NaN, infinities, `-0.0`, `1e308` and 2^53.
  * NUMERIC limits.
  * DATE `0001-01-01` and `9999-12-31`.
  * Strings such as `''`, `'a '`, `'NaN'` and `'2024-02-29'`.
  * NULL in every pool.

  About a quarter of the rows are exact duplicates. Each case runs on its own database, a boundary database that holds every pool value, and `extra_dbs` more seeded databases.
* **Predicates.** Nested `AND`/`OR`/`NOT` up to `max_depth` and comparisons of every type, including some mixed INT64/FLOAT64/NUMERIC comparisons. The generator also uses:
  * `IS [NOT] NULL`, `IS [NOT] TRUE/FALSE`, `BETWEEN`, `IN` lists with NULLs, `IS [NOT] DISTINCT FROM` and `LIKE`.
  * `IF`, `COALESCE`, `SAFE_CAST` and `CAST`.
  * Date functions, `IS_NAN`, `IS_INF`, `IEEE_DIVIDE`, `SAFE_ADD`, `SAFE.` functions and typed NULL literals.
* **Kinds.** About 60% of the cases are total. About 32% may use partial forms: arithmetic and casts that can overflow or fail, `ABS`, `DIV` and `DATE_ADD`. The other 8% add `RAND()`.

`Expr::tags` assigns each case to families such as `nested_boolean`, `safe_cast`, `date`, `float_special`, `numeric_boundary` and `null_literal`. The report gives coverage per family, source, variant and kind.

## Errors, volatility and guards

* **Total predicates** must satisfy the identity on every database. A difference is an `identity_violation`, which means an evaluator or generator defect.
* **Partial predicates** are checked for errors separately. A run-time error on either side is reported as `runtime_error` and is never compared. Their guarded twin must hold. The twin uses `SAFE_ADD` and `SAFE_MULTIPLY`, `SAFE.ABS`, `SAFE.DIV` and `SAFE.DATE_ADD` and `SAFE_CAST`. For a cast from STRING, the twin uses the short-circuit guard `IF(SAFE_CAST(x AS T) IS NULL, NULL, CAST(x AS T))`. A row-by-row guard oracle checks each row of `t` alone. Wherever the unguarded predicate evaluates, the guarded one must return the same truth value. Where it fails, the guarded one must still evaluate.
* **Volatile predicates** (`RAND()`) are excluded before running (`excluded_volatile`). The suite also respects the evaluator's own determinism flag (`excluded_nondeterministic`). For example, an `AND`/`OR` operand may fail after another operand has decided the result. BigQuery does not promise short-circuit evaluation, so the evaluator marks such a result nondeterministic and the case is not compared.
* **Truth values.** `SELECT (P) FROM source` counts TRUE, FALSE and NULL on every database. The smoke suite fails unless all three values occur.

## Rewrite mutations and chains

Each rule rewrites the partitioned query and states a claim. A chain applies one to three rules in order. Sometimes it ends with KumoSQL's own pipeline, `apply_rules(&canonical_rule_order(), sql)`, whose claim is its verification status.

| Rule | Claim | What it does |
| --- | --- | --- |
| `drop_null_branch` | mutant | Drops the `(P) IS NULL` branch. |
| `lost_duplicates` | mutant | Changes `UNION ALL` to `UNION DISTINCT`. |
| `negation_error` | mutant | Writes `NOT (a AND b)` as `NOT a AND NOT b` and `NOT (a < b)` as `a > b`. Otherwise it writes `P IS NOT TRUE`. |
| `duplicate_branch` | mutant | Repeats a branch. |
| `nan_blind_negation` | **safe (wrong)** | Pushes `NOT` inward and inverts `NOT (a < b)` to `a >= b`. This is a plausible unsafe rewrite marked safe: it is right except for FLOAT64 NaN. |
| `push_not_3vl` | safe | Pushes `NOT` inward with the three-valued identities only. It changes `=` and `<>` and leaves ordering comparisons alone. |
| `merge_negative_and_null` | safe | Merges `NOT (P)` and `(P) IS NULL` into `(P) IS NOT TRUE`. |
| `is_true_filter` | safe | Writes `P` as `(P) IS TRUE`. |
| `reorder_branches`, `trivial_conjunct`, `wrap_cte` | safe | Rotate the branches, add `(1 = 1) AND`, and read `t` through a CTE. |
| `kumosql_pipeline` | its verification | Runs KumoSQL's canonical verified rewrite pipeline. A step it leaves `unproven` makes no claim. |

`tlp_identity` also goes through the prover as a step: the unpartitioned query rewritten to its partition. This happens for total predicates only.

## Classification

Every step is checked three ways, independently: by its claim, by `prove_equivalent` with the typed schema, and by execution on the case's databases. A prover counterexample is loaded as typed `t` and `u` rows and replayed in `kumosql_eval`.

| Finding | Meaning | Must be |
| --- | --- | --- |
| `false_proof` | KumoSQL proved the pair, or its rewrite verification trusted the step, yet an error-free database separates the sides. NaN is out of reach on that database. | 0 |
| `bad_witness` | A prover counterexample on which both sides return the same bag. | 0 |
| `unsafe_marked_safe` | A rule claimed safety and a database separates the sides. | only planted |
| `identity_violation` | The identity fails for a total, deterministic predicate, a guarded twin fails, or the guard oracle disagrees. | 0 |
| `evaluator_failure` | The evaluator rejected generated SQL with an analysis error. | 0 |
| `needs_review` | A difference involves an unchecked premise, or a trusted pipeline edit changes results where NaN is reachable. A disclosed assumption cannot excuse automatically applying that edit. | 0 |

A proof can list `FLOAT64 values are never NaN` while NaN is within reach on the separating database. That proof is reported as `proven_under_violated_assumption`, not as a false proof. NaN is within reach when the database stores one, or when a FLOAT64 subexpression of `P` is NaN on some row (for example `SAFE_CAST('NaN' AS FLOAT64)`). The check errs towards "reachable": it may hide a false proof, but it never invents one. A counterexample that cannot be loaded, or that fails on the evaluator, is `refuted_unreplayable`, not a bad witness. Step outcomes are `agreed`, `agreed_unverified`, `detected`, `undetected` or `inconclusive`. Mutants carry no claim, so an undetected mutant is a coverage number, not an error. For example, dropping the NULL branch changes nothing when `P` is never NULL.

`classify` is a pure function, and planted verdicts test every class: `classifier_distinguishes_false_proofs_bad_witnesses_and_evaluator_failures`.

## Shrinking, replay and retained regressions

`shrink` reduces a failing case greedily until it reaches a fixed point or runs out of budget. The check is caller supplied: the same finding kind at a step of the same rule, on the case's own database. The shrinker tries, in order:

1. Dropping chain steps.
2. Simplifying the source and variant.
3. Removing rows, in halves and then one at a time.
4. Replacing predicate nodes by same-typed children or simpler literals.
5. Moving cells to earlier pool values.

Candidates are well typed by construction. The check re-runs the evaluator, and the prover when the class depends on it, so validity and the failure class are preserved. `rows_are_minimal` checks one-minimality on rows.

Shrinking is bounded by a number of attempts, not by time, so a shrunk finding does not depend on machine speed or load. `KUMOSQL_TLP_SHRINK_SECS` adds a wall-clock cap for an exploratory extended run only; a shrink it cuts short is reported as exhausted. The prover's per-pair timeout is still a wall clock. A finding class that depends on the prover's verdict can therefore change under heavy load. The two retained regressions do not depend on it: execution separates them.

`crates/kumosql-rewrite/tests/ternary_partition/regressions.json` keeps minimized synthetic regressions. Each record holds both SQL texts, the typed witness tables and both bags. The witness shape `{tables, left_bag, right_bag}` is the one the #93/#98 fixtures use. Each record also keeps the prover label and assumptions and its origin seed. FLOAT64 values are stored as exact strings (`"NaN"`, `"-0.0"`). The file is parsed strictly. Two tests use it:

* `retained_regressions_replay_exactly` re-runs every record on the evaluator and the prover. The bags, the prover label, the assumptions and the class must all match.
* `retained_regressions_are_found_again_from_their_seeds` regenerates each case from its seed, finds the failure again, shrinks it and compares the result with the record. Set `KUMOSQL_TLP_PRINT_FIXTURE=1` to print the regenerated record after a deliberate generator change.

Both current records are the planted `nan_blind_negation` fault, shrunk to one row. In one, a stored NaN separates the sides. In the other, the NaN comes from `SAFE_CAST('NaN' AS FLOAT64)`.

#98's `tiny_databases` support is reused for its conventions: exact typed bags, finding kinds that never turn finite agreement into a proof, and the witness shape. Its `Space` is not reused. Its pools have no NaN, infinities, DATE or NUMERIC boundaries, and it runs on `kumosql_prover::eval` rather than `kumosql_eval`.

## Budgets and the report

| Bound | Smoke | Extended default | Variable |
| --- | --- | --- | --- |
| Cases | 160 | 3,000 | `KUMOSQL_TLP_CASES` |
| Wall clock | 60 s | 1,800 s | `KUMOSQL_TLP_TIME_SECS` |
| Rows of `t` per database | 5 | 6 | `KUMOSQL_TLP_MAX_ROWS` |
| Extra seeded databases per case | 1 | 3 | `KUMOSQL_TLP_EXTRA_DBS` |
| Predicate depth | 3 | 4 | `KUMOSQL_TLP_MAX_DEPTH` |
| Prover timeout per pair | 2 s | 3 s | `KUMOSQL_TLP_PROVER_TIMEOUT_MS` |
| Shrink attempts per finding | 400 | 1,500 | `KUMOSQL_TLP_SHRINK_ATTEMPTS` |
| Shrink wall clock per finding | none | none | `KUMOSQL_TLP_SHRINK_SECS` |
| Findings shrunk per run | 6 | 25 | `KUMOSQL_TLP_MAX_SHRUNK` |

The extended suite seed is `KUMOSQL_TLP_SEED` (default 30800). The report is JSON (`kumosql.ternary_partition.report.v1`) with these fields:

* `stopped_by`: `case_limit` or `time_limit`.
* TLP outcomes per kind (`tlp_by_kind`) and per family (`tlp_by_family`).
* `truth_values`.
* `guarded_evaluation` counts.
* Per-rule outcomes, prover labels and pipeline verification statuses (`rules`).
* Finding counts and the findings, with their shrink statistics.

The extended run prints the report. With `KUMOSQL_TLP_REPORT=path` it writes the report to that file instead. That is the only file the suite writes. Both runs fail on any finding that is neither planted nor a known regression. Reports and fixtures hold synthetic values only.

## Results

On 2026-12-12, on `origin/main` 2dbcb90 plus this suite:

| Run | Cases | TLP holds | Errors and exclusions | Truth T / F / NULL | Findings |
| --- | --- | --- | --- | --- | --- |
| Smoke, seed 308 | 160 | all total cases | partial and volatile cases classified | all three | 0 unexpected |
| Extended, seed 30800, defaults (362 s) | 3,000 | 13,040 of 13,040 total-case runs | 249 runtime errors, 1,190 volatile, 22 nondeterministic | 20,744 / 25,475 / 13,360 | 0 unexpected, 17 planted caught |
| Extended, seed 4242, depth 5, 7 rows (293 s) | 3,000 | 12,635 of 12,635 total-case runs | 429 runtime errors, 1,225 volatile, 20 nondeterministic | 22,899 / 26,171 / 15,312 | 0 unexpected, 14 planted caught |

Times are for debug builds. The guard oracle checked 3,014 and 5,170 rows in the two extended runs with no disagreement, and guards absorbed 690 and 1,322 errors. The KumoSQL pipeline was proven on 1,007 and 931 steps and left 77 and 78 unproven, with no separated step. In the first extended run the mutants were caught, on execution or by a replayed prover refutation, 317 (`drop_null_branch`), 361 (`lost_duplicates`), 230 (`negation_error`) and 280 (`duplicate_branch`) times. No false proof, bad witness, identity violation or evaluator failure was found.

## Coverage gaps and limits

* **Unproved shapes.** `prove_equivalent` never proved the TLP identity: 2,608 and 2,527 unknown, with no refutation, in the two extended runs. It also never proved `merge_negative_and_null`. The partition recombination of the archived Python prover has no Rust counterpart yet. These are coverage gaps, not errors.
* **NaN and negated orderings.** Before #301 the prover accepted the planted inversion under a no-NaN assumption. The stored and computed NaN regressions now require an unknown verdict. Execution still separates the bags on each one-row witness.
* **One engine, finite pools.** Agreement is evidence on finite pools and small tables under `kumosql_eval`'s reading of BigQuery, not a statement about BigQuery. A fault that needs values outside the pools, more rows, collation, windows, `LIMIT`, arrays or structs is out of reach.
* **Planted fault exposure.** `nan_blind_negation` separates only when a FLOAT64 ordering comparison meets a reachable NaN. Most random applications agree: 17 of 382 and 14 of 380 in the two extended runs. The dedicated control `nan_blind_negation_is_caught_as_unsafe_marked_safe_not_as_a_false_proof` and the two retained regressions make its detection deterministic.
