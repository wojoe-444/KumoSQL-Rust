# Challenging successful proofs

An offline Rust integration test (#303) tries to falsify proofs the prover already found. It selects successful proofs, runs both queries on seeded synthetic databases with an independent evaluator and checks every premise each proof lists. A difference is then an in-domain counterexample, an out-of-domain stress case or inconclusive. The test also reads the automatic-acceptance answer for the same change, so it reports an out-of-domain difference that would still be applied automatically as an unsafe admission.

```sh
cargo test --offline -j 2 -p kumosql --test proof_challenge -- --nocapture
cargo test --offline -j 2 -p kumosql --test proof_challenge -- --ignored --nocapture
```

The first command runs the small offline suite, which takes about 5 s after the build. The second runs the opt-in extended challenge, which takes about 15 s. Neither needs a warehouse, network access, credentials or a solver. Nothing is written unless one of these variables is set. A relative path resolves against `crates/kumosql`, the test's working directory.

| Variable | Effect |
| --- | --- |
| `KUMOSQL_PROOF_CHALLENGE_REPORT` | Write the JSON report (`kumosql-proof-challenge-report-1`) |
| `KUMOSQL_PROOF_CHALLENGE_FIXTURES` | Write regenerated replay fixtures to this directory |
| `KUMOSQL_PROOF_CHALLENGE_COMMIT` | Record this commit under `observed.at` in regenerated fixtures |
| `KUMOSQL_PROOF_CHALLENGE_SEED`, `_ROWS`, `_DATABASES` | Override the extended run's bounds (defaults 303, 5 and 600) |

The test does not change the prover, the gate or any existing proof semantics. Finite agreement never increases proof strength. The four-mode analyst outcome of each proof is copied into the report unchanged, and the report has no verdict that reads as proved.

## What is challenged

The test runs every successful proof from two feeds:

* **Four-mode harness.** Every case of the smoke set and of `bigquery_v1` runs in each mode through the harness's own adapters and scoring (`modes::run`, `score::classify`, `score::attribute`), included by `#[path]`. Every run with status `proven` is selected, whatever its expected label or credit. See [the four-mode harness](four-mode-harness.md).
* **Targeted rules** (`tests/proof_challenge/targets.rs`). Hand-written pairs aim at one rule, premise or semantic edge each. Examples include #301, LEFT JOIN elimination under a declared key, DISTINCT removal, `COUNT(column)` under NOT NULL, implied conjuncts, mixed INT64 and FLOAT64 equality, casts at 2^53, NOT IN with NULLs, ties under `LIMIT` and collation. Some pairs are deliberately not equivalent. A pair the prover does not prove is listed as not proven and never counted.

Each selected proof keeps its mode, proof path (`proof_method`), the schema the prover received, its scope and its exact assumption texts. Identity pairs are tagged and counted separately.

## Independent execution

Both queries run with `kumosql-eval`. It is a separate crate that depends only on `kumosql-core` and the `kumosql-sql` parser. It shares no rule, canonical form, predicate solver or bounded evaluator with `kumosql-prover`. The prover's own `kumosql_prover::eval` and the tiny-database support built on it are deliberately not used.

**Shared dependencies.** The parser and AST (`kumosql-sql`) and core types (`kumosql-core`) are shared. A parser defect that misreads both queries the same way can hide a difference. The four-mode case loading and scoring code is shared with that harness. The premise checks are written in this test against evaluator values.

The observation follows the [verdict contract](equivalence-contract.md). It compares arity, evaluator column types and a bag of typed rows. When name checks are enabled, a case-only change to an output name counts as a difference even with zero rows. When the caller asks for row order, the test compares a sequence. Values compare with `kumosql_eval::group_key`. NaNs group together and both zeros group together. There is no tolerance, case folding or implicit cast, so an INT64 `1` differs from a FLOAT64 `1.0`. The evaluator uses a fixed clock.

## Generated databases

`generate.rs` is deterministic. The seed and bounds fix every database and its index, so a fixture can name the database it was shrunk from. Each column type has an ordered pool of values, with simpler values first.

| Type | Pool (in order) |
| --- | --- |
| INT64 | 1, 2, NULL, 0, -1, 2^53, 2^53 + 1, -2^53 - 1, INT64 max and min |
| FLOAT64 | 1, 2, NULL, 0, -0, NaN, +inf, -inf, -1.5, 2^53, 0.1, max |
| STRING | `a`, `b`, NULL, `A`, `a ` (trailing space), empty, `ß` |
| NUMERIC | 1, 2, NULL, 0, -1.5, 1e-9, NUMERIC max and min |
| BOOL, BIGNUMERIC, DATE, DATETIME, TIMESTAMP, BYTES | Small pools with NULL and calendar edges such as `0001-01-01`, `9999-12-31` and `2024-02-29` |
| `ARRAY<scalar>` | `[a]`, `[]`, NULL, `[a, a]`, `[a, b]`, `[a, NULL]` |

Other types, including structs, JSON, intervals and geography, have no generator. A pair that reads one is `unsupported`. It is never skipped silently.

Databases come in this order:

1. The empty database.
2. One uniform row per pool index, so joins on equal indexes match.
3. Duplicated rows.
4. Ties and broken uniqueness. One table gets two rows that share one column and differ elsewhere.
5. Seeded random bags biased towards early pool values.

When a proof lists a checkable premise, each database is followed by its repair, the closest database the premise allows. Repairs only drop rows. Mixed coercions, collation and runtime errors come from the queries the generator is paired with, such as INT64 against FLOAT64 comparisons, casts and overflow at the INT64 bounds.

## Premises, checked on the data

A premise is recognized only by its exact text. The test uses the harness's classification and never looks for words inside a text.

| Premise | Check on one database |
| --- | --- |
| Runtime errors are not modeled (the successful-results scope) | No data check. A runtime error on one side is a scope boundary |
| Supplied names and types | Holds by construction |
| `FLOAT64 values are never NaN` | Violated when any FLOAT64 cell is NaN |
| Declared facts (the note, NOT NULL, keys, foreign keys) | Every declared NOT NULL, unique key (NULLs grouped equal) and foreign key of the schema the prover received. Functional dependencies and row conditions are undecided |
| Anything else: ties, clocks, routines, exact arithmetic, name resolution, float reductions, a discharged text or an unknown text | Undecided, so the check fails closed |

The NaN check sees only base-table NaNs. A NaN computed from infinities would show as an in-domain difference, so the test fails rather than hiding it.

## Classification

Each database has one class. The first matching row wins.

| Class | Meaning |
| --- | --- |
| `unsupported` | The evaluator declined either side |
| `analysis_error` | The evaluator rejects either side before running it |
| `both_errors` | Both sides raised a runtime error, so there is no row evidence |
| `one_sided_error` | One side failed. This is outside the successful-results scope. It refutes interchangeability, not the scoped theorem |
| `agree` | No difference the observation sees |
| `nondeterministic`, `inexact` | A difference the evaluator marks as an uncontrolled choice or an inexact float reduction |
| `out_of_domain` | A difference on a database that violates a checkable premise. This is not a refutation of the restricted theorem |
| `undecided_premise` | A difference where nothing checkable is violated but some premise is undecided |
| `in_domain` | A difference where every premise was checked to hold. This is a counterexample to the proof |

The pair's verdict uses these classes and the gate's answer. The gate is `kumosql::rewrite::verify_rewrite_with(left, right, None, options).trusted()`, which current callers use for automatic acceptance.

| Verdict | When | Fails the run |
| --- | --- | --- |
| `in_domain_counterexample` | Any `in_domain` database | Yes |
| `unsafe_admission` | The gate admits a difference or one-sided error on input that violates no caller-supplied premise, even if the prover added a restriction such as excluding NaN | Yes |
| `admitted_on_declared_premise` | The gate admits, and every difference violates a declared premise the caller supplied. Reported apart. Whether a declaration may authorize a change is #302 | No |
| `restriction_respected` | Differences only outside the domain, and the gate refuses | No |
| `inconclusive` | Differences only under undecided premises, nondeterminism or inexact reductions | No |
| `finite_agreement` | No difference. This is evidence and never a proof | No |
| `unsupported` | Nothing was compared | No |

A failing verdict fails the run unless `tests/fixtures/proof_challenge/known_issues.json` lists that pair and verdict with an issue and a reason. A ledger entry that no longer reproduces is printed and does not fail the run, so a fix never breaks the test. Remove the entry when the fix is reviewed.

## Shrinking and replay

`shrink.rs` shrinks the SQL first and then the data. Each step must keep the class signature, which includes the class, the kind of observation and the exact violated or undecided premises.

* **SQL.** Edits are symmetric only. They remove an output column at the same position on both sides, a WHERE conjunct both sides spell the same, or a shared ORDER BY. For a public proof, each candidate is proved again and must list the same premises.
* **Data.** Rows are removed, then cells are replaced by earlier pool values until a fixpoint, or until the step bound stops the shrink and the test fails.

A fixture (`kumosql-proof-challenge-replay-1`, in `tests/fixtures/proof_challenge/replay/`) records the following:

* The generator version, seed, bounds and found database (`found_at`).
* The pair before and after shrinking.
* Options, table shapes and the prover's schema.
* Exact premise texts and states.
* The shrunk rows, both outputs and the classification.

Replay parses strictly and re-executes without the prover. It requires the recorded outputs, premise states and classification. It then regenerates the run from the seed and checks the found database. `observed` holds what the prover and gate answered at the recorded commit. It is informational, so a later fix changes it without making the fixture wrong. Planted fixtures depend on no prover and must regenerate exactly.

| Fixture | Classification |
| --- | --- |
| `planted_in_domain` | `in_domain:rows`. A planted claim that `v > 1` equals `v >= 1`, shrunk to one row with `v = 1` |
| `planted_declared_key` | `out_of_domain:rows`. A planted DISTINCT removal on a declared key, shrunk to two identical rows |
| `nan_not_lt_vs_ge` | `out_of_domain:rows`. The #301 pair, shrunk from a wider pair with a shared conjunct to one NaN row |
| `left_join_unique_key` | `out_of_domain:rows`. LEFT JOIN elimination under a declared key, shrunk to one fact row and two dimension rows that share the key |

To regenerate the fixtures, run this command and review the diff:

```sh
KUMOSQL_PROOF_CHALLENGE_COMMIT=<sha> KUMOSQL_PROOF_CHALLENGE_FIXTURES=$PWD/crates/kumosql/tests/fixtures/proof_challenge/replay cargo test --offline -j 2 -p kumosql --test proof_challenge shrinking
```

## NaN regression after #301

The unrestricted negated ordering now returns `Unknown` with a structured
`not_nan` condition. Neither direction has a ledger exception. The dedicated
test still executes both directions on NaN and the control values. It replays
the original restricted claim as a planted input to the challenge harness and
requires the current public gate to refuse the change. The saved witness
below records the original proof and its premises.

## Historical results at `2dbcb90` (Windows x64, 2026-12-12)

| | Small (seed 303, up to 3 rows and 48 databases per pair) | Extended (seed 303, up to 5 rows and 600 databases per pair) |
| --- | --- | --- |
| Four-mode runs proven and challenged: `sql`, `schema`, `project`, `contracts` | 18, 19, 20, 6 of 119 each (111 `contracts` runs unsupported) | Same |
| Targeted pairs proven and challenged | 15 of 26 | Same |
| Substantive and identity pairs | 77 and 1 | Same |
| `finite_agreement` | 67 | 67 |
| `admitted_on_declared_premise` | 9: six four-mode `contracts` runs and three targeted pairs | 9 |
| `unsafe_admission` | 2: #301 in both directions, both in the ledger | 2 |
| `in_domain_counterexample` | 0 | 0 |
| Databases by class | 3,653 agree and 91 out of domain | 45,237 agree, 1,320 out of domain, 103 both errors, 2 one-sided errors outside the domain and 11 unsupported |

Findings:

* **#301 reproduces through the public APIs.** The prover proves `NOT (x < 0)` against `x >= 0` with the NaN premise, and `trusted()` admits it. One NaN row returns one row on the `NOT (x < 0)` side and none on the other. NULL, both infinities, both zeros and finite values agree.
* **The NaN premise needs a type check.** Of 15 proofs that list it, 12 have no top-level FLOAT64 column in the generated tables. Examples include a DATE bound and the INT64 control of #301. The report marks these with `nan_without_float_column`. This flag alone cannot discharge the premise because an expression can still produce NaN.
* **Declared facts currently authorize automatic acceptance.** Every proof resting on a declared key or NOT NULL is admitted by `trusted()`. Duplicate keys and NULLs split the two queries, which is expected for a conditional proof. This is reported under #302 and does not fail the run.
* **No counterexample in the domain.** No proof in either feed has one at these bounds. This is evidence about the generated domain and never proof.
* **Evaluator limits appear in the extended run.** `kumosql-eval` declined two reductions: an INT64 `SUM` whose partial sums overflow although the total does not, and a FLOAT64 `SUM` that overflows to infinity.

## Limits

* Results describe the evaluator, not BigQuery. The evaluator has no collation and models some short-circuit and error orders in its own way. A collated pair is unsupported here. A one-sided error shows that the evaluator separates the two queries, not that BigQuery would.
* Pools and bounds are small and finite. A difference that needs a value outside every pool or more rows than the bound is not found. The test `finite_agreement_never_increases_proof_strength` shows a planted claim that agrees on every small database and fails at six rows.
* Undecided premises stay undecided. These include ties, clocks, routines, exact arithmetic, float reductions and discharged texts. A difference under one is inconclusive, unless the gate admits it.
* Only a base-table NaN violates the NaN premise. Functional dependencies and row conditions are not evaluated.
* The gate read here is the `trusted()` boolean. When #302 adds an explicit decision for automatic use, `PublicGate` in `challenge.rs` is the one place to switch.
* `sql` mode has no schema, so its data is generated from the case's declared types, which form one compatible resolution.
