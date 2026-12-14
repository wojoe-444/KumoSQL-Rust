# Bounded rule research: Calcite, SQLSolver and VeriEQL (#315)

This experiment samples rewrite identities from three upstreams, states their premises, and checks each one on every small database within a bound. It records where a premise can be dropped, where it cannot, and what BigQuery changes. It ends with a ranked backlog.

The unpublished Rust crate has its own `[workspace]`. The root build, tests and release exclude it. The repository Lean workflow checks the proofs and replays [synthetic observations](../../crates/kumosql-prover/tests/lean_rule_boundaries.rs) from the Rust evaluators. No verdict, rule or dependency of KumoSQL changes. The studies use local synthetic data and require no warehouse or credentials.

**Bounded evidence is not proof.** Agreement on every database within a bound says nothing beyond the bound. A witness shows that a premise matters for one input, not that the premise is the weakest one. Mechanically checked statements are listed separately and say exactly what they cover.

## Sources

Each source was read at a pinned revision. Line numbers refer to that revision. Upstream text and data were read, never copied: all SQL here is independent (status `independent`, as in [upstream regression intake](../../docs/upstream-regression-intake.md)).

| Source | Revision | Licence | Read | Use here |
| --- | --- | --- | --- | --- |
| [apache/calcite](https://github.com/apache/calcite) | tag `calcite-1.42.0` (tag object `94bda68b7b3deba4f23a62c03c5881a26128b9e1`, commit `c01f6b5519d4a906cf41bbe7843f5929662cf5fd`) | Apache-2.0 | `core/src/main/java/org/apache/calcite/rel/rules/`: `FilterAggregateTransposeRule.java` (`onMatch` at line 89, the no-key refusal at 94, `canPush` at 140 to 157), `AggregateJoinRemoveRule.java` (`onMatch` at 83 to 130), `FilterJoinRule.java` (`perform` at 74 to 200), `SortJoinTransposeRule.java` (Javadoc at 46 to 70, `calculateInnerSortFetch` at 201), `AggregateJoinTransposeRule.java`, `ProjectJoinRemoveRule.java`, `AggregateUnionTransposeRule.java`; `core/.../rel/core/JoinRelType.java` (`canPush*` at 206 to 233) | Premises of three rules, stated in our words |
| [SJTU-IPADS/SQLSolver](https://github.com/SJTU-IPADS/SQLSolver) | commit `dcc2a91d8971a4c4d30b055f99d7d8428a1b754b` (2025-11-22) | Apache-2.0 | `README.md` (verdicts `EQ`, `NEQ`, `UNKNOWN`), `sqlsolver_data/calcite/calcite_tests` (232 pairs; pair *n* is lines 2*n*−1 and 2*n*) | Pairs 76, 88, 114, 208 (filter–aggregate) and 215 (join removal) located as upstream instances of the shapes tested |
| [VeriEQL/VeriEQL](https://github.com/VeriEQL/VeriEQL) | commit `493cbb81000205e33b0623cfd1c39106fa035fae` (2026-03-26, `main`). Tag `v1.0` is `3b99928bf976c11cb59c9db6a177adba21f75798` and was not used | CC BY-NC-SA 4.0 (`license.md`) | `README.md` (bag semantics, list semantics only for `ORDER BY`), `experiments/2025_10_31/calcite.out` (397 Calcite pairs), `paper/counterexamples.csv` | The four Calcite pairs it refutes (indices 13, 166, 245, 326), as references only |

Attribution:

* Calcite: The Apache Software Foundation, Apache-2.0.
* SQLSolver: Haoran Ding, Zhaoguo Wang, Yicun Yang, Dexin Zhang, Zhenglin Xu, Haibo Chen, Ruzica Piskac and Jinyang Li, "Proving Query Equivalence Using Linear Integer Arithmetic", SIGMOD 2024 ([doi:10.1145/3626768](https://doi.org/10.1145/3626768)). Apache-2.0. Its Calcite pairs derive from Calcite's rule tests.
* VeriEQL: Yang He, Pinhan Zhao, Xinyu Wang and Yuepeng Wang, "VeriEQL: Bounded Equivalence Verification for Complex SQL Queries with Integrity Constraints", Proc. ACM Program. Lang. (OOPSLA) 2024. Its licence is NonCommercial-ShareAlike, which is incompatible with this MIT repository, so **no VeriEQL text, SQL or counterexample data is copied here**. Cases cite a benchmark index, and our SQL and witnesses were written independently.

Neither paper's full text was re-read for this experiment. Each source's observation, bag semantics and error model below come from its repository at the pin and from KumoSQL's existing adapter ([`sqlsolver.rs`](../../crates/kumosql-prover/src/sqlsolver.rs)).

| Source | Observation | Bags | Errors |
| --- | --- | --- | --- |
| Calcite rules | Rule-level transformation of relational algebra; no stated observation beyond equal results | Bags | Not modeled. `FilterJoinRule` refuses non-deterministic conditions (lines 77 and 81) |
| SQLSolver | `EQ` / `NEQ` / `UNKNOWN` on a pair; `NEQ` carries no counterexample | Bags (KumoSQL records "proved by SQLSolver under bag semantics") | Not modeled (`SQLSOLVER_ASSUMPTIONS`) |
| VeriEQL | Equivalence up to a bound on table size, with integrity constraints; refutations come with a database | Bags; lists only with `ORDER BY` | Its stored witnesses are concrete databases; overflow and error behavior were not examined here |
| This experiment | Bag of rows, or the set of bags BigQuery may return (`LIMIT` without `ORDER BY`), or a runtime error | Bags | Every expression evaluated on every row or pair (see [Errors](#errors-and-evaluation-order)) |

## What existed before

Mapped from [`docs/prover-rule-audit.md`](../../docs/prover-rule-audit.md), [`sqlsolver.rs`](../../crates/kumosql-prover/src/sqlsolver.rs) and the Lean experiments.

| Identity family | Rust prover | Lean | New here |
| --- | --- | --- | --- |
| Filter–aggregate transpose (HAVING on keys ↔ WHERE) | No rule; FA-1 and FA-2 are `unknown` | None | [`FilterAggregate.lean`](FilterAggregate.lean), FA-1 to FA-6 |
| Aggregate–join removal (LEFT join under DISTINCT aggregates) | Join removal only on a declared unique key (R-REL-03), `DISTINCT` rules (R-REL-11, R-REL-12). AJR-1 to AJR-3 get only a conditional proof | `Count.countDistinctRemoveLeft` (global `COUNT(DISTINCT)`), `Count.duplicateWitness`, `DistinctBridge.distinct_removal_iff`. SQLSolver pair 215 (unique grouped right side) is `GroupUnique.unusedLeftAfterGroup` | Grouped form, MIN/MAX probe, INNER and error witnesses |
| Filter–join placement under LEFT JOIN | Derived tables absorbed into a LEFT join chain (R-REL-06): FJ-1, FJ-2 `proven`; FJ-3, FJ-4 refuted | `FilterPush.leftJoin_filter`, `FilterPush.whereToOnCounterexample`, `Join.filteredRewrites`; error semantics in `GuardedErrors` | FJ-4 (ON conjunct of the preserved side) and FJ-5 (fallible conjunct) |
| Two-phase aggregation | `UNION ALL` aggregate pull-up only (R-REL-16) | None | TP-1 to TP-4 |
| Conditional aggregation (`FILTER` as `IF`) | None; the pairs stop at a floating-point refusal (below) | `Aggregates.sum_null` (SUM is NULL exactly when every input is NULL) | CA-1 to CA-4 |
| `LIMIT` through an outer join | Gate on nondeterministic selection (R-GATE-08, R-TIE-02) | `Bags.page_size` (a page has `min(limit, n − skip)` rows) | LO-1, LO-2 |

The optional SQLSolver backend (R-BACK-01) was not run: it needs a local JAR, and its `NEQ` has no counterexample. No rule here duplicates an existing Rust rule. FJ-1 and FJ-2 are kept as regression fixtures for rules that already exist.

## Identities, premises and witnesses

Tables, all `INT64`: `t(k, v)`, `u(k, w)`, `r(k, g, v)`, `rk(k, g, v)`. The SQL of every pair is in [`src/rules.rs`](src/rules.rs). Witness notation: `t[(k, v), ...]`, then original `|` rewrite. `MAX` is the largest `INT64`. Each witness is a smallest one in the bound (fewest rows, then enumeration order).

### Filter–aggregate transpose

Upstream theorem (Calcite `FilterAggregateTransposeRule`): a conjunct of a filter above an aggregate moves below it when it reads only group keys (line 144), when the aggregate has a group key (line 94, with the comment's `HAVING false` example), and, for grouping sets, when every grouping set contains the columns it reads (line 148). Upstream instances: SQLSolver pairs 76, 88, 114 and 208.

Mechanically checked ([`FilterAggregate.lean`](FilterAggregate.lean), Lean 4.24.0, no imports, axioms `propext` and `Quot.sound` only):

* `transpose`: for any row type, any key with decidable equality, any aggregate and any total `Bool` test `q` of the key, `(groupBy key agg rows).filter (q ∘ Prod.fst) = groupBy key agg (rows.filter (q ∘ key))` as lists. NULL keys are one group. WHERE and HAVING keep TRUE, so a three-valued predicate is `q` with UNKNOWN mapped to false.
* `globalCounterexample`, `rollupCounterexample`, `aggregatePredicateCounterexample`: the three Calcite premises are each needed, by `decide` on concrete lists.

Bounded checks (`t`: k ∈ {NULL, 0, 1}, v ∈ {NULL, 1, MAX} or {NULL, 0, 1}, up to 3 rows: 220 databases):

| Pair | Premise | Result in the bound |
| --- | --- | --- |
| FA-1 `HAVING k = 1` → `WHERE k = 1` | all | 163 equal, 19 both fail. **38 fail only in the original** and never only in the rewrite: `t[(NULL, 1), (NULL, MAX)]` overflows SUM in a group HAVING removes |
| FA-2 `HAVING k IS NULL` | all, NULL group | Same tallies; `t[(0, 1), (0, MAX)]` |
| FA-3 no group key, `HAVING FALSE` | dropped: group key | All 220 differ; `t[] => [] \| [(0)]` |
| FA-4 `HAVING MAX(v) > 0` → `WHERE v > 0` | dropped: reads only keys | 57 differ; `t[(NULL, NULL), (NULL, 1)] => [(NULL, 2)] \| [(NULL, 1)]` |
| FA-5 `ROLLUP (k)` with `k = 1` | dropped: every grouping set contains k | 136 differ; `t[(1, NULL)] => [(1, 1)] \| [(NULL, 1), (1, 1)]`. 84 databases are skipped because a ROLLUP input is empty (see caveats) |
| FA-6 grouping by a class, filter on a member (model only) | dropped: the filter respects grouping equality | 4 of 20 differ; `f[(-1), (1)] => [] \| [(1, 1)]` |

FA-6 is the BigQuery-specific premise that Calcite leaves implicit. `x` and `-x` stand for two values BigQuery groups together while a predicate can tell them apart: FLOAT64 `-0.0` and `0.0` under a test such as `IEEE_DIVIDE(1, x) > 0`, or `'a'` and `'A'` in a column with `COLLATE 'und:ci'` under a test that ignores the collation. Which member BigQuery reports for the group is unspecified. The model reports the least, so the original's answer is one admissible choice. `INT64` cannot express it, so FA-6 has no SQL replay.

### Aggregate–join removal

Upstream theorem (Calcite `AggregateJoinRemoveRule`): an aggregate over a LEFT (or RIGHT) join drops the join when it reads no column of the NULL-supplying side (line 96) and every aggregate call is `DISTINCT` (line 101), or there are none. Upstream instance of the sibling rule `ProjectJoinRemoveRule`: SQLSolver pair 215, already covered by `GroupUnique.unusedLeftAfterGroup`.

Bounded (`t` and `u` up to 2 rows each: 1,540 databases):

| Pair | Premise | Result |
| --- | --- | --- |
| AJR-1 `COUNT(DISTINCT t.v)` by `t.k` | all | 1,540 equal |
| AJR-2 `SELECT DISTINCT t.k` | all | 1,540 equal |
| AJR-3 `MIN`, `MAX` without `DISTINCT` | relaxed: `DISTINCT` | 1,540 equal: **the `DISTINCT` premise is sufficient, not necessary.** Duplicate-insensitive is the natural premise, but it is only checked here for MIN and MAX |
| AJR-4 `COUNT(*)` | dropped: duplicate-insensitive | 162 differ; `t[(0, NULL)] u[(0, 0), (0, 0)] => [(0, 2)] \| [(0, 1)]` |
| AJR-5 `JOIN` instead of `LEFT JOIN` | dropped: preserving join | 1,242 differ; `t[(NULL, NULL)] u[] => [] \| [(NULL, 0)]` |
| AJR-6 `ON t.k = DIV(1, u.w)` | errors | 972 fail only in the original; `t[(NULL, NULL)] u[(NULL, 0)]`. The rewrite removes an error and never adds one |

### Filter–join placement under LEFT JOIN

Upstream theorem (Calcite `FilterJoinRule` with `JoinRelType`): for LEFT, a WHERE conjunct may move into the left input (`canPushLeftFromAbove`, line 212) but not the right (219), and an ON conjunct may move into the right input (`canPushRightFromWithin`, 231) but not the left (225). Deterministic conditions only.

Bounded (`t`, `u` up to 2 rows each, three values per column: 3,025 databases):

| Pair | Premise | Result |
| --- | --- | --- |
| FJ-1 WHERE `t.v = 1` into `t` | all | 3,025 equal |
| FJ-2 ON `u.w = 1` into `u` | all | 3,025 equal |
| FJ-3 WHERE `u.w = 1` into `u` | dropped | 2,781 differ; `t[(NULL, NULL)] u[] => [] \| [(NULL, NULL, NULL)]` (also `FilterPush.whereToOnCounterexample`) |
| FJ-4 ON `t.v = 1` into `t` | dropped | 2,475 differ; `t[(NULL, NULL)] u[] => [(NULL, NULL, NULL)] \| []` |
| FJ-5 ON `DIV(1, u.w) = 1` into `u` | errors | 27 fail **only in the rewrite**: `t[] u[(NULL, 0)] => [] \| error`. With `t` empty the original evaluates nothing |

### Two-phase aggregation (VeriEQL index 326)

VeriEQL refutes a Calcite pair that sums per-`(deptno, job)` minimums in place of a per-`deptno` sum. That split is valid only when each partial group has one row. Our pairs use `r(k, g, v)`: k, g ∈ {0, 1}, v ∈ {NULL, 1, 2}, up to 3 rows (455 databases).

| Pair | Premise | Result |
| --- | --- | --- |
| TP-1 `SUM` of partial `SUM` | none | 455 equal |
| TP-2 `SUM` of partial `MIN` | dropped: `(k, g)` unique | 148 differ; `r[(0, 0, 1), (0, 0, 1)] => [(0, 2)] \| [(0, 1)]` |
| TP-3 as TP-2 on `rk`, inputs with a repeated `(k, g)` skipped | all | 175 equal, 280 skipped |
| TP-4 TP-1 with v ∈ {−1, 1, MAX}, k = 0 (84 databases) | errors | 2 fail only in the rewrite: `r[(0, 0, -1), (0, 1, 1), (0, 1, MAX)] => [(0, MAX)] \| error`. The partial sum overflows, the total does not |

Uniqueness is sufficient for TP-2, not necessary: 132 inputs in the bound repeat `(k, g)` and still agree, the first with an all-NULL partial group. VeriEQL's right side also divides a sum by a count and casts to an integer for `AVG`. BigQuery's `AVG` of `INT64` is `FLOAT64`, so that part has no BigQuery counterpart and is not tested.

### Conditional aggregation (VeriEQL index 13)

VeriEQL refutes a Calcite pair that replaces `SUM(CASE WHEN c THEN x ELSE 0 END)` with `SUM(x) FILTER (WHERE c)`. BigQuery has no `FILTER` clause. `SUM(IF(c, x, NULL))` is its spelling (`t` up to 3 rows: 220 databases).

| Pair | Result |
| --- | --- |
| CA-1 `SUM(IF(k = 1, v, 0))` vs `SUM(IF(k = 1, v, NULL))` | 116 differ; `t[(NULL, NULL)] => [(0)] \| [(NULL)]`. In the bound they differ **exactly** when some row fails `k = 1` and no row has `k = 1` with a non-NULL `v` (test `the_conditional_sum_differs_exactly_when_a_zero_meets_no_contribution`) |
| CA-2 CA-1 restricted to inputs with such a row | 100 equal, 120 skipped |
| CA-3 `COUNTIF(k = 1)` vs `SUM(IF(k = 1, 1, 0))` | 1 differs: the empty table, `[(0)] \| [(NULL)]` |
| CA-4 `COUNTIF(k = 1)` vs `COUNT(IF(k = 1, 1, NULL))` | 220 equal, empty table included |

`Aggregates.sum_null` is the mechanised reason: SUM is NULL exactly when every input is NULL.

### `LIMIT` through an outer join (VeriEQL index 166)

VeriEQL refutes a Calcite pair that copies `LIMIT ... OFFSET` into the preserved side of a RIGHT join, so the offset applies twice. At `calcite-1.42.0`, `SortJoinTransposeRule` pushes `fetch = offset + fetch` with no offset (Javadoc lines 54 to 70), which is LO-2. Without `ORDER BY`, BigQuery may return any rows, so both sides are compared as **sets of possible bags** (`t` up to 3 rows, `u` up to 2: 150 databases).

| Pair | Result |
| --- | --- |
| LO-1 `LIMIT 1 OFFSET 1` copied below | 99 differ; `t[(0, 0), (0, 0)] u[] => one of {[(0, NULL)]} \| one of {[]}`. Row counts differ, so no tie-breaking reconciles them (`Bags.page_size`) |
| LO-2 `LIMIT 2` below, `LIMIT 1 OFFSET 1` above | 150 equal as sets of possible bags |

### Not reproduced

VeriEQL also refutes Calcite index 245, a self-join under `ANY_VALUE`. Its stored database repeats one salary value, on which both sides seem to return that value, so the difference could not be seen. It is recorded as unresolved and not tested. `ANY_VALUE` is nondeterministic in BigQuery and outside these pairs.

## BigQuery caveats

* **NULL.** GROUP BY puts NULL keys in one group, so a key test must decide the NULL group as a whole (FA-2). WHERE, HAVING and ON keep only TRUE. A padded row has NULL right columns, which is why FJ-3 fails. SUM over only NULLs is NULL (CA-1).
* **Duplicates.** Bag semantics throughout. A LEFT join multiplies preserved rows by their matches, so only duplicate-insensitive aggregates survive its removal (AJR-4).
* **Coercions.** All columns are `INT64`. BigQuery's `/` returns `FLOAT64`, so the pairs use `DIV`. Upstream pairs written for Calcite's integer `AVG` and `CAST(... AS INTEGER)` do not carry over (TP).
* **Collation, NaN and ±0.** Grouping equality can be coarser than what a predicate observes (FA-6). BigQuery's [floating-point semantics](https://cloud.google.com/bigquery/docs/reference/standard-sql/data-types) say, for both `GROUP BY` and `DISTINCT`: "All zero values are considered equal when grouping" and "All `NaN` values are considered equal when grouping". A key test moved below a GROUP BY must be a function of the grouping class. Collation-aware comparisons are, while functions that ignore the collation, or tests that separate `-0.0` from `0.0`, are not. FLOAT64 keys and collations are not replayed here.
* **Ordering.** `LIMIT` without `ORDER BY` is compared as a set of possible results (LO). KumoSQL's prover refuses both LO pairs as nondeterministic.
* **Errors and evaluation order.**<a id="errors-and-evaluation-order"></a> [BigQuery logical operators](https://docs.cloud.google.com/bigquery/docs/reference/standard-sql/operators#logical_operators) allow reordering or skipping operands of `AND` and `OR`. [Conditional expressions](https://docs.cloud.google.com/bigquery/docs/reference/standard-sql/conditional_expressions) have stronger guarantees about which branches run. For the join predicate in FJ-5, the model evaluates both operands on every candidate pair. The evaluator can skip `DIV` after a false key comparison. This accounts for 144 evaluations where the evaluator returns rows and the model reports an error. On FA-1 and FA-2 the evaluator behaves as if it skipped the overflowing aggregate of a discarded group (38 evaluations each). On TP-4 it declines a partial sum that exceeds the INT64 range although the total fits.
* **A concrete error introduced by a rewrite.** In FJ-5, take an empty `t` and one row `u(k = NULL, w = 0)`. No candidate pairs reach the original join predicate. The pushed filter evaluates `DIV(1, 0)` on the right input. Both the model and `kumosql-eval` return no rows for the original and report division by zero for the rewrite. [The replay test](tests/replay.rs) checks this direction and a nonzero control. The proof excludes runtime errors, so it cannot authorize an edit when errors are observable ([#302](https://github.com/wojoe-444/KumoSQL-Rust/issues/302)). No live BigQuery outcome was measured.
* **Rollup over no rows.** The query syntax reference says only that "In the empty grouping set, all rows are aggregated down to a single group". What a ROLLUP returns over an empty input was not established, so such inputs are unmodelled (FA-5), and the Lean witness avoids them. FA-3 relies on the same page: HAVING needs "`GROUP BY` or aggregation" in the query.

An upstream theorem holds for its algebra. Whether it applies to a BigQuery query also needs the caveats above, and the mapping from SQL to the algebra.

## KumoSQL replay

At `1b2ac90`, [`tests/replay.rs`](tests/replay.rs) checks two things.

1. `kumosql-eval` agrees with the model on every database in every bound, apart from the counted cases above. Of 55,303 evaluations, 55,082 agree, 220 are the order-dependent errors and 1 is the TP-4 decline. 85 sides the model leaves unmodelled are skipped. The model and the evaluator were written independently, so this checks the model and the SQL spelling. It does not check BigQuery.
2. The public prover's verdicts (`ProveOptions::default()` with the declared schema) are recorded. The test fails if a pair that differs in rows is proven, if a proof that errors tell apart lacks the runtime-error assumption, or if a recorded `proven` or `not equivalent` is lost.

| Verdict | Pairs |
| --- | --- |
| Proven | FJ-1, FJ-2, FJ-5. FJ-5 rests on "runtime errors ... are not modeled", which the rewrite-only error in the bound makes material |
| Not equivalent, checked counterexample | FA-3, FA-4, AJR-4, AJR-5, FJ-3, FJ-4, TP-2 |
| Unknown | FA-1, FA-2, FA-5, AJR-1 to AJR-3 (conditional proof only), AJR-6, TP-1, TP-3, TP-4, CA-1 to CA-4, LO-1, LO-2 |

No proof contradicted a bounded witness where both queries returned rows. The prover leaves FA-1 and FA-2 unresolved even under the total, error-free semantics of the Lean model. CA-1 and CA-3 are refuted in the bound, but the prover stops at "aggregation order may affect a floating-point result" before searching, although every column is declared `INT64`. The `IF` branches seem not to be typed as `INT64`. This was not investigated further.

[`tests/examples.rs`](tests/examples.rs) has seven examples whose answers were worked out by hand before any run. Each passes through the model and `kumosql-eval`.

## Ranked backlog

Ranked by expected coverage and by how directly the evidence carries over. None of these is implemented. All stay out of automatic rewriting until a proof covers the rule as implemented.

| Rank | Rule | Expected coverage | Adversarial fixtures | Refuse when | Evidence still needed |
| --- | --- | --- | --- | --- | --- |
| 1 | Move HAVING conjuncts that read only plain GROUP BY keys into WHERE, during canonicalization | Common in generated SQL; four SQLSolver Calcite pairs have the shape. FA-1, FA-2 become provable | FA-3 to FA-5, the NULL group (FA-2), and FLOAT64 or collated keys (FA-6) once the evaluator can replay them | No group key; ROLLUP, CUBE or GROUPING SETS unless every set contains the columns; a conjunct reads an aggregate or a non-key column; the test is not a function of the grouping class; volatile or correlated conjuncts | `transpose` covers the list model. Still needed: binding canonical HAVING and GROUP BY to it, and a decision on errors. The rewrite removes errors (38 inputs), so it fits the existing runtime-error assumption only as a refinement |
| 2 | Remove a LEFT join under GROUP BY when no column of the right side is read and every aggregate is duplicate-insensitive (`COUNT(DISTINCT)`, `MIN`, `MAX`, plain grouping) | AJR-1 to AJR-3 move from conditional to proven, with no uniqueness fact | AJR-4 to AJR-6; `ARRAY_AGG(DISTINCT)` and `STRING_AGG(DISTINCT)` without `ORDER BY` (their element order is unspecified); `ANY_VALUE` | INNER, RIGHT or FULL toward the read side; any duplicate-sensitive aggregate (`COUNT(*)`, `SUM`, `AVG`, non-DISTINCT `ARRAY_AGG`); an ON condition that can fail, unless errors are set aside | A grouped Lean lemma generalizing `Count.countDistinctRemoveLeft`, and a list of the aggregates proven duplicate-insensitive |
| 3 | Make the counterexample search reach `SUM(IF(c, int, 0 or NULL))` over declared `INT64` columns | CA-1 and CA-3 move from unknown to refuted. A refutation only, with no new proof rule | CA-1 to CA-4, plus `FLOAT64` operands that must stay refused | Any operand that may be `FLOAT64` | Why the input check classifies these as floating point, then a regression test |
| 4 | Two-phase aggregation: `SUM` of partial `SUM`; partial `MIN` or `MAX` only on a declared unique `(k, g)` | Pre-aggregation and materialized-view reuse; TP-1, TP-3 | TP-2, TP-4; `FLOAT64` (rounding order); `AVG` | `FLOAT64`; `INT64` unless overflow is set aside or ruled out by row conditions; partial `MIN` without a declared key | A Lean lemma for sum splitting over a partition, and the error policy for partial overflow |
| 5 | Refute pushes through ROLLUP and grouping sets by search | FA-5 moves from unknown to refuted | FA-5 and CUBE or GROUPING SETS variants | Grand-total semantics over empty input unknown | BigQuery's documented empty-input behavior, then an evaluator check |
| 6 | Error-aware placement of fallible ON conjuncts | Only matters under an error-observing mode; FJ-5 is proven today under the runtime-error assumption | FJ-5, AJR-6 | Any fallible conjunct moved where it runs on more rows | A decision on an error-observing mode. `GuardedErrors` is a starting point |
| 7 | `LIMIT` through a preserved outer-join side as `offset + fetch` | Narrow; LO-2 | LO-1, fanout through duplicates in `u` | Every nondeterministic selection, until outcome sets are modeled | A proof over outcome sets. The bounded check covers only 150 small inputs |

[Issue #362](https://github.com/wojoe-444/KumoSQL-Rust/issues/362) tracks the grouping-key rule in rank 1. [Issue #107](https://github.com/wojoe-444/KumoSQL-Rust/issues/107) already covers join removal when the consumer cannot observe fanout (rank 2). [Issue #363](https://github.com/wojoe-444/KumoSQL-Rust/issues/363) tracks counterexample search for conditional sums (rank 3).

## Follow-up proofs and evaluator replay

The Lean runner checks 122 observations against the models through [RuleReplay.lean](RuleReplay.lean). It checks the number of distinct inputs for each operation and compiles the generated equalities with the Lean kernel. These observations cover specific executions. The general theorems below concern the models. The Rust projection, parser, evaluator and compiled code remain outside those proofs.

* **Grouping-key filters ([#362](https://github.com/wojoe-444/KumoSQL-Rust/issues/362), 16 observations).** [HavingPush.lean](HavingPush.lean) checks the slot and type of a nullable INT64 key. Under eager evaluation, HAVING succeeds exactly when the WHERE form succeeds and every discarded group succeeds. If both fail, the first error payload can differ. The Rust evaluator defers reporting aggregate errors until a result is read. `RuleReplay.deferred_eq` proves equality under this second policy for every accepted binding. The replay moves an actual parsed predicate, checks the resulting AST against the independently parsed WHERE query, and compares COUNT and SUM payloads or overflow. It covers equality and IS NULL over empty inputs, duplicates, and overflowing kept or discarded groups. General name resolution, grouping sets, volatile expressions and automatic rewriting remain outside this check.
* **DATE_ADD ([#360](https://github.com/wojoe-444/KumoSQL-Rust/issues/360), 30 observations).** [DateAdd.lean](DateAdd.lean) separates bounded day arithmetic from calendar months. From January 31, two one-month steps lose days in February that a two-month step retains. The replay includes 1900 and 2000, a mid-month control, NULL and both date bounds. An outward step followed by its inverse can fail even when adding zero succeeds. The two implementations exchange civil dates so that each computes its own day numbers. The extreme count controls check that adding INT64_MIN days or INT64_MAX months fails normally and returns NULL under SAFE.DATE_ADD.
* **FLOAT64 casts ([#368](https://github.com/wojoe-444/KumoSQL-Rust/issues/368), 76 observations).** [Int64Cast.lean](Int64Cast.lean) decodes raw bits and rounds with integer arithmetic. Each evaluator runs CAST and SAFE_CAST on the same 19 inputs. Five inputs expose the bounded evaluator's stricter cutoff in both operations. They are ±9.21e18, the two representable values immediately inside ±2^63, and −2^63 itself. A runtime error and SQL NULL have separate encodings. The bounded model records the discrepancy so that fixing the cutoff also requires updating that model.

To run these studies alone, use the following commands from the repository root with Lean 4.24.0 on PATH. Omit `--rule-boundaries` for the full suite.

```sh
python3 -ISB experiments/check_lean.py --rule-boundaries
python3 -ISB experiments/proof-coverage/coverage.py
```

## Running the bounded study

```sh
cd experiments/rule-research
cargo test --offline -j 2
cargo fmt --check
cargo clippy --offline -j 2 --all-targets -- -D warnings
```

The first test build compiles `kumosql-eval` and `kumosql-prover` into this directory's `target/` (about 11 minutes on the Windows machine used, with two jobs). Later runs take about 40 seconds, most of it the evaluator replay. The model alone (`--test bounded`) runs in under a second. `Cargo.lock` started as a copy of the root lock file, so versions match the workspace.

The original standalone proof needs Lean 4.24.0, as in [`lean-joins/lean-toolchain`](../lean-joins/lean-toolchain), and no other files.

```sh
lean -j1 -DwarningAsError=true FilterAggregate.lean
```

Checks took 0.8 s and, in one cold run, 17 s. Each printed only the expected axiom lists: `propext` for `keys_filter`, `propext` and `Quot.sound` for `transpose`, and none for the three counterexamples. The file uses no `sorry`, `axiom` or `native_decide`. [`experiments/check_lean.py`](../check_lean.py) compiles every `.lean` file under `experiments/`, so the existing Lean workflow will also check this module. The workflow itself is unchanged.

| File | Contents |
| --- | --- |
| `src/model.rs` | The bag model, aggregates, joins and bounded enumeration |
| `src/rules.rs` | The 27 pairs: SQL, premises, bounds and model queries |
| `src/lib.rs` | The bounded runner and its report |
| `tests/bounded.rs` | Exact tallies and smallest witnesses for every pair, role checks, the CA-1 characterization and the TP-2 non-necessity count |
| `tests/examples.rs` | Hand-worked examples through the model and `kumosql-eval` |
| `tests/replay.rs` | `kumosql-eval` agreement over every bound, and the recorded prover verdicts |
| `FilterAggregate.lean` | `transpose` and the three premise counterexamples |

## Gaps in the original bounded study

* Bounds are small: at most three rows per table, three values per column, `INT64` only. FLOAT64, NUMERIC, STRING, collations and NaN are argued, not replayed.
* The model's error reading is one admissible order. BigQuery's actual behavior for FA-1, FA-2, FJ-5 and TP-4 is not established.
* `transpose` is about lists in a small model. Nothing connects it to the prover's canonical forms yet, and it says nothing about errors, grouping sets or collation.
* AJR and TP have no new mechanised lemma. The grouped aggregate–join removal and partial-sum splitting are bounded only.
* SQLSolver was not run, and SQLSolver pair verdicts were not read. Paper texts were not re-read.
* Necessity is shown only for the premises as stated. AJR-3, CA-1 and TP-2 show three stated premises that are sufficient but not necessary. No weakest premise is claimed.
