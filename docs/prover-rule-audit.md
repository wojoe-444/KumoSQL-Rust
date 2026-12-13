# Prover rule and trust audit

Audit for issue #94 under epic #90. This is a map, not a change: it records what the Rust prover does at commit `61069cd` (`main`), which facts and assumptions each rule needs, where a guard can be bypassed, and which paths no test pins. No behavior changed. Nothing here is a certificate; where a statement was checked by running code it says **confirmed**, where it comes from reading code it says **by inspection**.

Revision note. Sections 1 to 12 keep the historical basis: they describe `61069cd` and were not rewritten for later changes. A later revision corrected statements that were wrong at that baseline: the R-RES-04 cross-reference, R-RES-05 and R-RES-06, and inventory rows N-06 to N-10 and N-14 (marked "corrected" in section 10). Section 13 records what pull requests #130, #136, #137 and #145 changed, and what later merges touch in this audit's scope. This revision is based on `main` at `e9cc5cc`. Neither revision ran code. Corrections come from reading the sources at `61069cd` and `e9cc5cc`. Between them the code behind the corrected rows is unchanged except for the join-rule changes in section 13.

Search tips. Every rule has a stable ID. Use your editor's find or `grep` on:

- `R-GATE`, `R-RES`, `R-EXPR`, `R-REL`, `R-LOGIC`, `R-SEARCH`, `R-TIE`, `R-MOD`, `R-BACK`, `R-DOWN`: rule families (sections 2.1 to 2.10).
- `A-` assumption entry points (section 3). `U-` uniqueness consumers (section 5). `X-` runtime-error, NaN, closed-query, LIMIT and schema matrix rows (section 6). `F-` findings (section 7). `C-` consolidation candidates (section 8). `G-` untested paths (section 9). `N-` resolution inventory (section 10). `P-` pending-PR trace rows (section 11).
- Tags in the "Gaps" column: `[untested]`, `[no-near-miss]`, `[nan]`, `[collation]`, `[lossy-eq]`, `[errors]`, `[ties]`, `[identity]`, `[provenance]`.

Contents: 1 [Proof pipeline](#1-proof-pipeline-trace) · 2 [Rule catalog](#2-rule-catalog) · 3 [Assumption entry points](#3-assumption-entry-points) · 4 [Facts through #56 to #58](#4-facts-from-dataform-config-to-the-prover-56-to-58) · 5 [Uniqueness checks compared](#5-uniqueness-checks-compared) · 6 [Errors, NaN, closed queries, LIMIT, schema](#6-runtime-errors-nan-closed-queries-limit-and-output-schema) · 7 [Bypass findings](#7-where-a-rule-can-bypass-a-guard) · 8 [Consolidation candidates](#8-consolidation-candidates) · 9 [Untested paths](#9-untested-paths) · 10 [Resolution inventory for #99](#10-resolution-inventory-for-99) · 11 [Pending PRs (read-only)](#11-pending-pull-requests-read-only-trace) · 12 [Reproduction](#12-reproduction-and-observed-results) · 13 [Update after #130, #136, #137 and #145](#13-update-after-130-136-137-and-145)

## 0. Scope and baseline

- Baseline: `origin/main` at `61069cd`. Prover crate: `crates/kumosql-prover/src`. Downstream callers were read only where they build the facts a proof uses (`kumosql-refactor`, `kumosql-mcp`, `kumosql-analysis`, `kumosql-pipeline` loader).
- Line numbers are those of `61069cd` and will drift. Symbols are stable.
- `canonical.rs` means `crates/kumosql-prover/src/canonical.rs`; `join_rules.rs` and `union_rules.rs` are in `src/canonical/`.
- The meaning of "unconditional", "scoped", "conditional", "witnessed difference" and "unresolved" follows the decision table in the #96 pull request (#129, `docs/equivalence-contract.md`; unmerged at the baseline, on `main` since). This document does not redefine them.
- Not covered: `kumosql-eval`'s own evaluator, `kumosql-rewrite` rules, and the prover-touching pull requests #125 to #128 (named in section 11 so nobody assumes they were read).
- Local effects: reading this audit and running its commands is offline. The optional SQLSolver and Z3 backends are external processes the caller starts; none was run.

## 1. Proof pipeline trace

One call to `prove_equivalent` (`equivalence.rs:prove_equivalent`) goes through these stages. Each stage can end the proof with `Unknown` (never `Proven`) and most append to `assumptions`.

| Stage | Where | What happens | Ends the proof when |
| --- | --- | --- | --- |
| 1 SQLX masking | `sqlx.rs:Input::pair` | Compare SQLX blocks and references, mask interpolations by content and require identical original sources for dynamic fragments. | Invalid masks, mismatched blocks or references and changed dynamic sources return `Unknown`. |
| 2 Parse | `equivalence.rs:single_query` | Each side must be exactly one query. `extended_syntax` opts into Spark/Calcite forms. | Not one query, or parse error. |
| 3 Nondeterminism gate | `smt.rs:nondeterminism`, `volatile.rs:scan_query` | Per-row volatile calls, approximate aggregates and `TABLESAMPLE` block. Order-dependent aggregates, positional windows and inner `LIMIT` block unless a declared or derived key decides them, or `same_tie_breaking` turns them into a listed assumption. Root `LIMIT` without `ORDER BY` blocks. | Any blocking site on either side. |
| 4 Output shape | `smt.rs:prove_queries_within` | Column count must match (else `NotEquivalent`). With `compare_names` the known, non-empty names must match (else `NotEquivalent`). | Count or name difference. |
| 5 Closed queries | `closed.rs:prove_closed` | Only when `ignore_row_order`. Queries with no tables, parameters or functions are evaluated and compared, with inferred output types. | Not closed, evaluator error, different types, bags or runtime value kinds. Falls through to stage 6. |
| 6 Canonical proof | `smt.rs:static_proof` then `static_proof_with` | Both queries are canonicalized (section 2.2 to 2.4). Pass one with `propagate_constants=false`, pass two with it `true`. Equal canonical text and AST is `canonical`. | Canonicalization refuses (`CanonError::Unsupported`), or forms differ. |
| 7 Predicate alignment | `smt.rs:align`, `slots_select`, `logic.rs:filter_equivalent` | Every filter slot (`WHERE`, `HAVING`, `QUALIFY`, outer-join `ON`) is replaced by a placeholder. If the rest is identical, each differing pair must keep the same rows under three-valued logic, first with no facts, then with the slot's declared `NOT NULL` and type facts. | Rest differs, or any pair not shown equivalent. Records `NAN_ASSUMPTION` when any pair differed. |
| 8 Counterexample search | `search.rs:find_counterexample` | Small generated databases, evaluated by `eval.rs`. A difference counts only if both queries run without error on the same database. | Only runs after stage 6 and 7 fail. A hit makes `NotEquivalent`. |
| 9 Conditional proof | `smt.rs:conditional_proof`, `candidates` | Candidate facts (`NOT NULL`, unique, foreign key) are read off the canonical forms, then minimized. A soundness guard replays the search on databases that satisfy the conditions. | Result is `SmtStatus::ProvenConditionally`, which `prove_parsed` maps to `EquivalenceStatus::Unknown`, copies `conditions`, and clears `assumptions`. |
| 10 Deadline | `smt.rs:settle_deadline`, `deadline.rs` | A shared thread-local deadline. Anything reached after it passed is reported as `Unknown` with `timed_out`, except a replayed counterexample. | Time limit. |
| 11 Oracle | `equivalence.rs:consult_oracle` | Only when still `Unknown` and not timed out. A disagreement on synthetic data makes `NotEquivalent` with method `oracle execution`. Agreement is a diagnostic only. | n/a |
| 12 Verifier SQL | `equivalence.rs:build_bag_verifier_sql` | Text for the caller to run. Not evidence, not a proof. | n/a |

Not in this path: `containment.rs` (separate API, section 2.8), `difference_surface.rs`, `lift_subqueries.rs`, and the optional backends `sqlsolver.rs` and `z3.rs`. They are not called by `prove_equivalent`. The module docs of `lib.rs`, `sqlsolver.rs` and `z3.rs` say they run from `kumosql prove-sql-sqlsolver`; `crates/kumosql-cli` has no such command at `61069cd`, so they are library-only today (finding F-13).

Downstream "conditional retry" patterns (the caller retries with more facts):

- `kumosql-mcp` `compare.rs:prove_pair`: first with no schema, then with the project's facts. `with_facts` marks the second.
- `kumosql-mcp` `compare.rs:find_needed`: drops facts one at a time to find the minimal needed set.
- `kumosql-analysis` `model_reuse.rs:prove`: after an `Unknown`, merges derived tables (`merge_derived_all`) and proves again, appending an assumption note.
- `kumosql-refactor` `pipeline_equivalence.rs:prove_models` builds the schema (`prover_schema(pipeline)`), optionally retries with conditions, and records which facts the proof used.

## 2. Rule catalog

Columns: **ID**; **Rule**; **File and symbol**; **Prerequisites** (what must be true of the query and the facts); **Assumptions recorded** (text pushed into `assumptions`, or none); **Refusal** (what it does when a prerequisite fails); **Test**; **Gaps**. A `Test` of "indirect" means a test proves pairs the rule helps with but none asserts the rule fired.

### 2.1 Gates before a proof (R-GATE)

| ID | Rule | File and symbol | Prerequisites | Assumptions recorded | Refusal | Test | Gaps |
| --- | --- | --- | --- | --- | --- | --- | --- |
| R-GATE-01 | Dynamic SQLX requires source identity | `sqlx.rs:Input::pair`, `smt.rs:dynamic_identity` | Identical original sources and parsed queries that pass input checks | The masked expression compiles to the same deterministic SQL on both sides | Different dynamic sources are `Unknown`. | `soundness.rs::dynamic_sqlx_can_comment_out_a_filter`, `sqlx_inputs.rs::different_interpretations_cannot_share_a_proof` | Dynamic fragments cannot supply SQLX output keys or reach fallback evaluators. |
| R-GATE-02 | One query per side | `equivalence.rs:single_query` | Parses to one `Statement::Query` | none | `Unknown` with the reason. | `equivalence.rs` tests | none |
| R-GATE-03 | Unsupported constructs refused | `canonical.rs:precheck` | No pipe syntax, recursive `WITH`, table functions, named windows, lambdas, `WITH` expressions, `TABLE`/`MODEL` arguments, reserved names `__a0`, `__t0`, `__p0` | none | `CanonError::Unsupported`, so no canonical proof. | `canonical.rs` test `refuses_unmodeled_constructs` | `[untested]` reserved-name refusal. |
| R-ARRAY-01 | Lateral expansion and membership | `canonical/unnest.rs`, `smt.rs:nondeterminism` | Preserve input order, multiplicity and offset identity. Replace an equality-based existence test only in positive WHERE conjuncts. | Existing tie checks for observed array order | Unsupported layouts or ambiguous bindings refuse normalization. | `tests/unnest.rs` | No general struct layout inference. |
| R-GATE-04 | Per-row volatility, approximation and sampling block | `volatile.rs:scan_query`, `smt.rs:nondeterminism` | none | none | `Unknown` with the blocking sites. | `smt.rs` test `volatile_calls_block`; `soundness.rs::row_selection_and_volatility` | none |
| R-GATE-05 | Stable-per-query calls (`CURRENT_DATE`, ...) | `smt.rs:nondeterminism` | none | "CURRENT_DATE/CURRENT_TIMESTAMP-style calls return the same value in both queries (evaluated at the same time)" | none; proves under the assumption. | indirect | `[untested]` assumption text not asserted. |
| R-GATE-06 | User-defined routines assumed deterministic | `smt.rs:nondeterminism`, `canonical.rs:ROUTINE_ASSUMPTION` | none | `user-defined functions are deterministic` | none; proves under the assumption. | `volatile.rs` test checks the scan (`routines`) only | `[untested]` no proof-level assertion that the assumption is listed. |
| R-GATE-07 | Order-dependent aggregates and positional windows block unless a key decides | `smt.rs:nondeterminism`, `tie_determinism.rs:check_query_ties` | A declared unique key covered by the `ORDER BY` or `PARTITION BY`, or `same_tie_breaking` | The key text, or `SAME_TIE_BREAKING_ASSUMPTION` plus the site | `Unknown` plus `TIE_HINT`. | `coverage.rs` (five tie tests); `features.rs::tie_detection`; `rules.rs::an_inner_limit_is_stable_when_it_orders_by_a_declared_key` | `[collation]` a key covers an ordering by `=`, not by the ordering's own equality (U-05). |
| R-GATE-08 | Inner `LIMIT` blocks unless its `ORDER BY` covers a key | `smt.rs:nondeterminism` (`scan.inner_limits`) | As above | The key text | `Unknown` | same | `[ties]` a root `LIMIT` is not held to this rule (X-05, F-05). |
| R-GATE-09 | `LIMIT` without `ORDER BY` blocks | `smt.rs:nondeterminism` (`q.limit.is_some() && q.order_by.is_empty()`) | Root query only | none | `Unknown` | `soundness.rs::row_selection_and_volatility`; confirmed by probe | none |
| R-GATE-10 | Output arity and known-name check | `smt.rs:prove_queries_within` | `output_columns` known on both sides | none | `NotEquivalent` (a refutation with no database) | `smt.rs` test `output_names_and_counts`; `soundness.rs::output_names_matter` | `[identity]` names compared lower-cased; exact case is not certified (#96). Output types are not compared outside closed queries (X-06). |
| R-GATE-11 | Ordered mode needs `ORDER BY` on both | `smt.rs:static_proof_with` | `ignore_row_order = false` | adds a tie diagnostic when forms match | `Unknown` | `equivalence.rs` test `row_order` | `[ties]` equal `ORDER BY` text does not prove a total order. |
| R-GATE-12 | Deadline | `smt.rs:settle_deadline`, `deadline.rs` | `timeout` set | none | `Unknown`, `timed_out`; assumptions and conditions cleared | `exact_and_timeout.rs` (eleven timeout tests) | none |

### 2.2 Name resolution (R-RES)

Detail and hazards are in section 10 (N-01 to N-14). One row per rule here.

`canonical/reshape.rs` resolves the input of a `PIVOT` or `UNPIVOT` privately.
Structural comparison preserves the ordered buckets, aggregate inputs, tuple
positions, row labels and null policy. Omitting the policy means `EXCLUDE NULLS`.
The predicate solver can compare filters inside the input. Outer filters see
only the result binding, which inherits no key or nullability facts.

For a known input layout, a literal `PIVOT` can become a grouped projection.
The proof records the exact column list assumption when using a declared table.
Every unused column remains a group key. Each direct-column `SUM`, `AVG`,
`MIN`, `MAX`, `COUNT` or `COUNTIF` receives a conditional argument with a
NULL fallback. `COUNT(*)` becomes `COUNTIF` on the bucket predicate.
A NULL bucket uses `IS NULL`. The input stays unfiltered, preserving duplicate
rows and unmatched groups. With no keys the aggregate is global, even over
empty input. Unknown layouts, mixed literal domains, ambiguous output names
and unsupported aggregate shapes prevent this expansion. See `tests/reshape.rs`.

The private shadow plan in `plan/lower/reshape.rs` requires a closed, typed
input with unique names. It records a separate result binding and preserves
the input slot order for implicit keys and carried columns. Its PIVOT subset
uses direct reads, INT64, BOOL or binary STRING selectors, and INT64 results
from counts or integer SUM, MIN and MAX. It rejects more than 1,024 output
cells from the bucket and aggregate lists. UNPIVOT requires equal types at
each tuple position and uniform STRING or INT64 labels. EXCLUDE NULLS drops
only an all-NULL tuple. No verdict or certificate rule relies on these nodes.

| ID | Rule | File and symbol | Prerequisites | Assumptions recorded | Refusal | Test | Gaps |
| --- | --- | --- | --- | --- | --- | --- | --- |
| R-RES-01 | Inline non-recursive CTEs, scope-correct | `canonical.rs:inline_ctes`, `substitute_ctes` | Unique CTE names per `WITH`; no `FOR SYSTEM_TIME` on a CTE | none | `Unsupported` on repeat names, `FOR SYSTEM_TIME` | `features.rs::cte_and_alias_scoping`; canonical test `ctes_and_derived_tables` | `[untested]` a CTE inlined twice duplicates its volatile sites (blocked by R-GATE-04). |
| R-RES-02 | Rename every table, CTE and subquery alias to `__aN` | `canonical.rs:resolve_factor` | none | none | `Unsupported` for aliased parenthesized joins and unknown FROM items | canonical tests | none |
| R-RES-03 | Qualify column references with the owning source | `canonical.rs:lookup` | Known columns, or a single schema-less source at the root scope | `QUALIFIED_ASSUMPTION` when a qualified name passes a schema-less scope | `unresolved` list; `unsupported` when ambiguous; unresolved names that match an alias refuse | `features.rs::cte_and_alias_scoping` (indirect) | `[untested]` the assumption text. |
| R-RES-04 | `USING (k)` becomes `ON l.k = r.k`, merged column kept | `canonical.rs:resolve_twj` | Left side certain; right side one source | `USING_ASSUMPTION` | `Unsupported` when the left side is not certain | `coverage.rs::full_join_using_is_read`, `full_join_using_differences_are_not_proven`, `using_left_side_names_the_remedy` | `[lossy-eq]` the type assumption is not checked (N-05). |
| R-RES-05 (corrected) | A plain `*` or `alias.*` is the declared column list | `canonical.rs:expand_star` | One FROM item with no joins, an aliased base table, a non-empty duplicate-free schema column list, no `EXCEPT` or `REPLACE` | `<table> has exactly its declared columns (declared)` | star stays as written when columns are unknown or the form is not plain; `EXCEPT` names and `REPLACE` expressions are only normalized (N-06) | `rules.rs::star_is_the_declared_column_list`; `coverage.rs::star_replace_is_read`, `star_replace_differences_are_not_proven` | `[provenance]` result depends on the schema's column list. |
| R-RES-06 (corrected) | Select aliases in `GROUP BY`, `HAVING`, `QUALIFY`, `ORDER BY`; ordinals in `GROUP BY` and `ORDER BY` only (N-07) | `canonical.rs:resolve_group_key`, `resolve_alias_refs`, `ordinal` | Alias or ordinal in range; an alias that may also be a column is refused | none | `Unsupported` for `ORDER BY` of a set operation that is not an output name | canonical test `aliases_in_group_and_having` | none |
| R-RES-07 | Table identity: lower-case dotted key, any unique suffix | `schema.rs:resolve_key`, `kumosql-sql ast.rs:TableName::key` | none | none | `None` only when two registered tables share the spelling | `schema.rs` test `suffix_lookup_is_unique_or_nothing` | `[identity]` confirmed cross-project and letter-case conflation (F-02). |

### 2.3 Expression normalization (R-EXPR)

| ID | Rule | File and symbol | Prerequisites | Assumptions recorded | Refusal | Test | Gaps |
| --- | --- | --- | --- | --- | --- | --- | --- |
| R-EXPR-01 | `IF` to `CASE`, `IFNULL` to `COALESCE`, simple `CASE` to searched | `canonical.rs:norm_function`, `norm_case` | Plain calls (no `OVER`, `DISTINCT`, `ORDER BY`) | none | other shapes left as written | `soundness.rs::sugar_rewrites`; canonical test `sugar` | `[errors]` `CASE` branch selection preserved, evaluation order not modeled (X-01). |
| R-EXPR-02 | `COALESCE` flatten, dedupe, stop at first non-NULL literal | `canonical.rs:norm_coalesce` | none | none | none | `soundness.rs::three_valued_values` | `[untested]` no near miss with a failing argument after the literal. |
| R-EXPR-03 | `BETWEEN` to a range, `IN (x)` to `=`, `IN` lists sorted and deduplicated | `canonical.rs:norm_expr` | none | none | none | `soundness.rs::sugar_rewrites` | `[errors]` `x` is duplicated: safe only with R-GATE-04. |
| R-EXPR-04 | `NOT` pushed through `AND`/`OR` and comparisons | `canonical.rs:push_not` | none | `NAN_ASSUMPTION` (`FLOAT64 values are never NaN`) when `<`, `<=`, `>`, `>=` is negated | none | `soundness.rs::de_morgan_and_negation`; `soundness.rs::not_in_null_trap` | `[nan][untested]` no test asserts the assumption text. |
| R-EXPR-05 | `AND`/`OR` flattened, sorted, deduplicated, `TRUE`/`FALSE` absorbed | `canonical.rs:norm_logic` | none | none | none | canonical test `commutativity_and_orientation` | `[errors]` operand order changes, which BigQuery leaves unspecified (X-01). |
| R-EXPR-06 | Comparison orientation, `NULL` comparison to `NULL` | `canonical.rs:norm_binary`, `fold_comparison` | operand cannot fail | none | `cannot_fail` guard | canonical test `commutativity_and_orientation` | none |
| R-EXPR-07 | Constant folding, checked integer arithmetic only | `canonical.rs:fold_arithmetic`, `norm_literal` | no overflow | none | overflow leaves the expression | `exact_and_timeout.rs::integer_constants_stay_inside_int64` | none |
| R-EXPR-08 | Exact arithmetic: sums and products as polynomials | `exact.rs`, `canonical.rs:exact_normalize` | `SmtOptions::exact_arithmetic`; operands visibly exact | `EXACT_ARITHMETIC_ASSUMPTION`, `OPERAND_ASSUMPTION`, `ORDER_ASSUMPTION`, `FIXED_POINT_ASSUMPTION` | FLOAT64, casts, `/`, strings left alone | `exact_and_timeout.rs` (eleven tests) | `[errors]` overflow is assumed away (#96: cannot discharge overflow). `ProveOptions` has no field for it; only `SmtOptions` (F-12). |
| R-EXPR-09 | Constant offsets of a declared exact column combined | `canonical.rs:reassociate_offsets` | column declared `INT64`, `NUMERIC` or `BIGNUMERIC` | the declared-type fact text | none otherwise | `rules.rs::offsets_of_a_declared_integer_column_combine_when_the_signs_agree`, `a_filter_through_an_offset_uses_the_declared_type` | none |
| R-EXPR-10 | `IS NOT NULL` dropped next to a predicate that rejects `NULL` | `canonical.rs:drop_implied_not_null` | in `WHERE`, `ON`, `HAVING`, `QUALIFY` only | none | other places keep it | `rules.rs::a_redundant_is_not_null_is_dropped_only_in_filters` | none |
| R-EXPR-11 | `WHERE` equalities fix declared `INT64` columns as constants (pass two) | `canonical.rs:propagate_constants` | declared `INT64`, no grouping or window, projection only | the declared-type fact text | skipped otherwise | `rules.rs::a_where_equality_fixes_a_declared_integer_column` | none |
| R-EXPR-12 | `COUNT(literal)` to `COUNT(*)`, `COUNT(c)` to `COUNT(*)` on a `NOT NULL` column | `canonical.rs:norm_function`, `count_not_null` | not null-supplied by an outer join; projection and `HAVING` only | `t.c is NOT NULL (declared)` | skipped for `QUALIFY`, `ORDER BY` | `smt.rs` test `declared_facts_prove_outright`; `soundness.rs::declared_facts`; canonical test `declared_facts` | `[no-near-miss]` nullable column and outer-joined side only covered by the `null_supplied` code. |
| R-EXPR-13 | Root `ORDER BY` without `LIMIT` dropped for bag comparison; subquery `ORDER BY` without `LIMIT` dropped | `canonical.rs:canonicalize_query`, `norm_query` | sort expressions cannot fail; position not root or array | step text only | kept when a sort expression can fail | `equivalence.rs` test `row_order` | none |

### 2.4 Relational rules (R-REL)

| ID | Rule | File and symbol | Prerequisites | Assumptions recorded | Refusal | Test | Gaps |
| --- | --- | --- | --- | --- | --- | --- | --- |
| R-REL-01 | `LEFT JOIN` to `INNER JOIN` when `WHERE` rejects the `NULL` row | `canonical.rs:left_to_inner_by_rejection`, `rejects_null_row`, `truth`, `nullness` | no `RIGHT`/`FULL` join in the chain; predicate never TRUE on an all-`NULL` right row (a fixed list of strict functions) | none | keeps `LEFT` | canonical test `null_rejection_analysis`; `soundness.rs::outer_join_traps` | `[no-near-miss]` the strict-function list (`nullness`) has no per-function test. |
| R-REL-02 | `LEFT JOIN` to `INNER JOIN` by declared foreign key | `canonical.rs:left_to_inner_by_foreign_key`, `foreign_key_match`, `key_equalities` | declared FK, child columns declared `NOT NULL`, `ON` is only equalities of child columns to parent columns, right side is a base table | FK text and each `NOT NULL` text (`declared foreign key`) | keeps `LEFT` | `soundness.rs::declared_facts`; canonical test `declared_facts` | `[lossy-eq][collation][no-near-miss]` no type or collation check; no nullable-FK or partial-key test. |
| R-REL-03 | Remove a join on a declared unique key (`LEFT`, `INNER`) | `canonical.rs:eliminate_joins`, `removable_join` | schema present; no `SELECT *`; right alias read nowhere else (`ON` and `ORDER BY` included); `LEFT`: the `ON` pins every column of a unique key with `=`; `INNER`: FK plus `NOT NULL` plus parent unique | `(key) is unique in T (declared key)` plus the FK text for `INNER` | keeps the join | `soundness.rs::declared_facts`; canonical test `declared_facts` | `[lossy-eq][collation][no-near-miss]` confirmed false proof class (F-01). |
| R-REL-04 | Inner joins flattened, `ON` moved to `WHERE`, operands sorted | `canonical.rs:flatten_inner_joins`, `norm_select` | all inner or cross, no `NATURAL`, no alias on parenthesized joins | none | otherwise unchanged | `soundness.rs::joins`; canonical test `joins` | none |
| R-REL-05 | Derived table merged into the query reading it | `canonical.rs:absorb_one`, `mergeable`, `mergeable_joined` | plain select, no distinct, grouping, window, limit, `QUALIFY`; every read replaced; no bare alias use | none | `failed = true` leaves it | `soundness.rs::ctes_subqueries_and_lifting`; canonical test `ctes_and_derived_tables` | `[errors]` expressions move across filters: relies on X-01. |
| R-REL-06 | Derived table merged into a join chain (`LEFT` right side, preserved side) | `canonical.rs:absorb_join_operand` | no wildcard projection, no named window; `LEFT` right side only plain columns, filter moves into `ON` | none | stays when `RIGHT`/`FULL` involved | `rules.rs::a_filtered_right_operand_of_a_left_join_moves_into_on`, `a_filtered_preserved_operand_filters_the_result`, `derived_operands_of_right_and_full_joins_stay_in_place` | none |
| R-REL-07 | Projection over an ordered `LIMIT` subquery moved inside | `canonical.rs:merge_limited_projection` | outer only projects; inner `ORDER BY` reads table columns | step text only | skipped | indirect (`coverage.rs` pairs over `ORDER BY ... LIMIT 5`) | `[untested]` no assertion the step fires; no near miss (outer filter, aggregate, subquery in projection). |
| R-REL-08 | Identity projection over a subquery removed | `canonical.rs:identity_inner`, `norm_query` | exactly all columns, same names, no `ORDER BY`/`LIMIT` | step text only | kept | canonical test `ctes_and_derived_tables` | none |
| R-REL-09 | `EXISTS` selects `1`; `EXISTS` and `IN` over a provably empty query | `canonical.rs:norm_query`, `norm_expr`, `provably_empty` | no aggregate or window in the `EXISTS` | none | kept | `rules.rs::exists_subqueries_ignore_what_they_select`, `predicates_over_a_subquery_without_rows` | none |
| R-REL-10 | Aggregates over no rows become one constant row | `canonical.rs:aggregates_over_nothing` | `WHERE FALSE` or `NULL`, no grouping, plain aggregate calls | step text only | skipped | `rules.rs::aggregates_over_no_rows_return_one_row` | none |
| R-REL-11 | `GROUP BY` without aggregates to `DISTINCT`; `DISTINCT` over every group key dropped; `DISTINCT` over a one-row aggregate dropped | `canonical.rs:group_by_and_distinct` | all items plain expressions; keys covered by projection | none | skipped for `ROLLUP`, `CUBE`, sets | canonical test `grouping_and_sets`; `soundness.rs::grouping_distinct_and_sets` | `[collation]` grouping equality and `DISTINCT` equality are the same function in BigQuery, so this is consistent; see U-03 for the key case. |
| R-REL-12 | `DISTINCT` over a declared key of the only table dropped | `canonical.rs:group_by_and_distinct` (last block) | one base table, projection is plain columns containing a unique key | `(key) is unique in T (declared key)` | kept | `soundness.rs::declared_facts` | `[collation][lossy-eq][no-near-miss]` confirmed on a `STRING` key (F-01). |
| R-REL-13 | Set operations: flatten, sort, deduplicate, idempotence | `canonical.rs:norm_set_expr`, `canonical_set_op` | no `CORRESPONDING`/mode | step text only | kept | `soundness.rs::grouping_distinct_and_sets`; `rules.rs::a_parenthesised_left_set_operand_is_flat` | none |
| R-REL-14 | Semi join: join to a derived table unique on the compared columns read as `EXISTS` | `join_rules.rs:semi_or_anti`, `unique_on`, `join_key_type` | derived table grouped or `DISTINCT` on exactly the compared columns; each compared pair `=` with declared, equal, exact types (`INT64`, `NUMERIC`, `BIGNUMERIC`, `BOOL`, date and time types) | `X and Y have the same T type (declared)` | stays a join | `rules.rs::a_join_with_a_derived_table_unique_on_the_compared_columns_is_a_semi_join`, `near_misses_of_the_semi_join_keep_their_multiplicity` | `FLOAT64` and `STRING` are refused for lack of equality guarantees (the guard R-REL-03 lacks, C-01). |
| R-REL-15 | Anti join: `LEFT JOIN ... WHERE d.m IS NULL` read as `NOT EXISTS` | `join_rules.rs:semi_or_anti` | tested column compared in `ON` or a non-`NULL` literal in the derived table | none | stays a join | `rules.rs::a_left_join_whose_unmatched_rows_are_kept_is_an_anti_join`, `near_misses_of_the_anti_join_keep_their_null_semantics` | none |
| R-REL-16 | `UNION ALL` aggregate pull-up (`SUM` of `COUNT`, `MIN`, `MAX`) | `union_rules.rs:pull_up_union_aggregates` | outer groups by branch key columns; no other use of the aggregate column | none | stays | `rules.rs::counts_minimums_and_maximums_of_grouped_branches_are_read_over_the_union_of_rows`, `near_misses_of_the_union_pull_up_stay_as_written` | none |
| R-REL-17 | Unused `UNION ALL` columns pruned | `union_rules.rs:prune_union_columns`, `droppable` | pruned branch expression cannot fail | none | kept | `rules.rs::unused_columns_of_a_union_all_are_dropped_from_every_branch`, `a_union_column_that_may_fail_or_is_read_is_kept` | none |

### 2.5 Three-valued predicate solver (R-LOGIC)

| ID | Rule | File and symbol | Prerequisites | Assumptions recorded | Refusal | Test | Gaps |
| --- | --- | --- | --- | --- | --- | --- | --- |
| R-LOGIC-01 | `filter_equivalent`: both predicates keep the same rows | `logic.rs:filter_equivalent` | linear terms, `IN` lists, `IS NULL`, opaque atoms | caller must record `NAN_ASSUMPTION` | `Decision::Unknown` beyond budget or unreadable | `logic.rs` tests; `features.rs::predicate_prover_api`; `soundness.rs::predicate_solver_proofs` | `[nan]` the solver is total-order, so the NaN assumption is owed by every caller (F-04). |
| R-LOGIC-02 | `implies`, `never_true`, `disjoint`, `equivalent_3vl` | `logic.rs` | as above | as above | as above | `features.rs::predicate_prover_api` | as above |
| R-LOGIC-03 | Facts: `not_null`, `integer`, `exact` terms from declared columns | `smt.rs:facts_for` | table schema; alias not null-supplied for `WHERE`; `ON` uses visible aliases | fact texts joined into assumptions only when used (second attempt) | no facts for `HAVING`/`QUALIFY` | `soundness.rs::declared_facts`; `rules.rs::a_filter_through_an_offset_uses_the_declared_type` | none |
| R-LOGIC-04 | Strings compared by dense rank, dates and booleans as constants | `logic.rs:Konst` | literals only | none | opaque for columns | `logic.rs` tests | `[collation]` literal comparison under a non-binary collation is not modeled. |
| R-LOGIC-05 | Alignment and slot replacement | `smt.rs:align`, `slots_select` | all non-filter structure identical | `NAN_ASSUMPTION` when any pair differs | `None` when structures differ | `smt.rs` test `predicate_alignment_proves_filters` | none |

### 2.6 Counterexamples and conditional proofs (R-SEARCH)

| ID | Rule | File and symbol | Prerequisites | Assumptions recorded | Refusal | Test | Gaps |
| --- | --- | --- | --- | --- | --- | --- | --- |
| R-SEARCH-01 | Bounded counterexample search | `search.rs:find_counterexample`, `eval.rs` | evaluator models every construct used | none | no database found means no answer | `soundness.rs::proofs_survive_independent_search`; `features.rs::counterexamples_are_small_and_explained` | `[collation]` the evaluator has no collation; a witness is a fact about the evaluator. |
| R-SEARCH-02 | Candidate conditions (not null, unique, foreign key) | `smt.rs:candidates`, `Condition` | column pairs joined by `=` or read | the condition text; `check_sql` counts violations | capped at 40 candidates | `smt.rs` tests `conditional_not_null`, `conditional_foreign_key`; `features.rs::conditional_proofs_carry_check_sql` | `[provenance]` the `Unique` condition is the null-safe one (`GROUP BY` semantics), while `check_sql` uses `GROUP BY`; consistent. |
| R-SEARCH-03 | Minimize conditions, then guard soundness by search | `smt.rs:conditional_proof` | proof exists with all candidates | extra assumptions that are not conditions | `None` when a database meeting the conditions refutes | `features.rs::refuted_pairs_keep_their_conditions` | none |
| R-SEARCH-04 | Oracle evaluator on seeded datasets | `equivalence.rs:consult_oracle`, `synthetic.rs` | `ProveOptions::oracle` set; result still `Unknown` | diagnostic "evidence, not proof" | none | `features.rs::oracle_hook`, `synthetic_datasets_cover_edges` | none |

### 2.7 Ties and volatility (R-TIE)

| ID | Rule | File and symbol | Prerequisites | Assumptions recorded | Refusal | Test | Gaps |
| --- | --- | --- | --- | --- | --- | --- | --- |
| R-TIE-01 | Window site deterministic when `PARTITION BY` and `ORDER BY` cover a unique key of the input | `tie_determinism.rs:check_query_ties_with_keys`, `Analyzer::select`, `row_number_key`, `SqlxKey::window_key` | Declared key, grouping columns, complete distinct row, global aggregate or a prior `QUALIFY ROW_NUMBER() = 1` partition. A SQLX output key requires an unchanged projection of the key and no subsequent row removal. Joined input keys are capped at 16. | Key basis in `judged_assuming`, including the null-safe premise for a SQLX assertion or unchecked merge key | finding with a fix | `features.rs::tie_detection` and `tie_determinism.rs` unit tests | `[collation]` U-05. |
| R-TIE-02 | `LIMIT` site deterministic when `ORDER BY` covers a key | `tie_determinism.rs` (`q.limit`) | same | key basis | finding | `rules.rs::an_inner_limit_is_stable_when_it_orders_by_a_declared_key` | `[ties]` the prover's gate (R-GATE-08) applies it to inner `LIMIT` only. |
| R-TIE-03 | `ARRAY_AGG`/`STRING_AGG` decided by an `ORDER BY` containing the aggregated value | `volatile.rs:order_decides` | aggregated expression appears in `ORDER BY` | none | otherwise order-dependent | `volatile.rs` unit tests | `[collation]` ties under collation or `-0.0` against `0.0` can order alike yet print differently. |
| R-TIE-04 | `same_tie_breaking` opt-in | `smt.rs:nondeterminism` | `ProveOptions::same_tie_breaking` | `SAME_TIE_BREAKING_ASSUMPTION` plus the site | never reaches volatile calls | `coverage.rs::tie_dependent_constructs_prove_under_the_tie_assumption`, `the_tie_assumption_never_proves_a_difference`, `the_tie_assumption_does_not_reach_volatile_calls` | none |

### 2.8 Other analyses in the crate (R-MOD)

| ID | Rule | File and symbol | Prerequisites | Assumptions recorded | Refusal | Test | Gaps |
| --- | --- | --- | --- | --- | --- | --- | --- |
| R-MOD-01 | Containment: equal, stronger filter, set operations, set semantics | `containment.rs:prove_contained`, `stronger_filter` | stronger filter only when root does not aggregate or window (or only `HAVING`/`QUALIFY` differ) | canonical assumptions, fact texts, `ERRORS_ASSUMPTION` | `Unknown` or `NotContained` with a witness | `containment.rs` unit tests (four); `features.rs::containment_for_reuse` | `[nan]` confirmed: no `NAN_ASSUMPTION` (F-04). No timeout flag or conditions field. |
| R-MOD-02 | Difference surface: filter difference, join kind, conditions | `difference_surface.rs:find_difference_surface` | canonical forms equal except one filter, or one join kind, or conditional proof | none in the result type | `None` | `features.rs::difference_surfaces`; unit tests | `[nan]` `verified` has no assumption list. |
| R-MOD-03 | Closed queries evaluated | `closed.rs:prove_closed` | literals, derived tables, filters, `UNION ALL`, `INT64`/`BOOL`/`STRING` arithmetic | `ERRORS_ASSUMPTION` and the evaluator note | evaluator error is `Unknown` | `rules.rs::queries_that_read_no_data_are_compared_by_value`, `empty_and_null_closed_queries_require_matching_output_types` | `[errors]` see X-02. |
| R-MOD-04 | Lift inline subqueries into CTEs, verified by re-canonicalization | `lift_subqueries.rs:lift_subqueries`, `verified`, `correlated` | not correlated, no nested CTE reference | none | left in place with a diagnostic | `features.rs::lifting_round_trips`; `soundness.rs::ctes_subqueries_and_lifting` | `[provenance]` its check is the canonicalizer, so a canonicalizer bug validates a bad lift. |

### 2.9 Optional backends (R-BACK)

| ID | Rule | File and symbol | Prerequisites | Assumptions recorded | Refusal | Test | Gaps |
| --- | --- | --- | --- | --- | --- | --- | --- |
| R-BACK-01 | SQLSolver proves bag equivalence | `sqlsolver.rs:prove_equivalent_sqlsolver`, `translate_query` | caller runs the JAR; schema covers every table; no volatile, `LIMIT`, window, array | `SQLSOLVER_ASSUMPTIONS` (three) | `NEQ`, controls equal, translation refusal: all `Unknown` | `sqlsolver.rs` unit tests (`LIMIT` and volatile refusals) | `[nan][collation][errors]` "columns without a type are treated as INT" is a modeling assumption; no NaN or collation line; `ignore_row_order` and `compare_names` are not inputs (F-10). |
| R-BACK-02 | `Backend::Auto` runs the native prover first with `conditional: false`, then SQLSolver | `sqlsolver.rs:prove_equivalent_with_backend` | schema present for SQLSolver | per stage | refuted pairs are not sent on | `sqlsolver.rs` unit tests | none |
| R-BACK-03 | Z3 proves a narrow single-`SELECT` fragment | `z3.rs:prove_equivalent_z3` | `UNSAT` on every difference, `SAT` on the row domain, `UNSAT` on a control | `Z3_ASSUMPTION_*` constants | `sat`, `unknown`, timeout, error: `Unknown` | `z3_backend.rs` (fifteen tests; real-Z3 ones skip without `z3`) | `[collation]` `Z3_ASSUMPTION_STRINGS` says "no column carries a COLLATE" but the schema cannot say it (F-10). |

### 2.10 Downstream consumers (R-DOWN)

| ID | Rule | File and symbol | Prerequisites | Assumptions recorded | Refusal | Test | Gaps |
| --- | --- | --- | --- | --- | --- | --- | --- |
| R-DOWN-01 | Pipeline schema from loaded models | `kumosql-refactor pipeline_equivalence.rs:prover_schema` | `Model.non_null`, `Model.unique_keys`, `pipeline.source_unique_keys` | proof assumptions list declared keys | none: every fact enters as `(declared)` | `kumosql-refactor` tests | `[provenance]` includes incremental merge keys (F-03). |
| R-DOWN-02 | Pair proof without then with facts | `kumosql-mcp compare.rs:prove_pair`, `find_needed` | project facts | `with_facts` flag and needed-fact list | `Unknown` returns the first result | `kumosql-mcp` tests | `[provenance]` `with_facts` is the only signal that facts were used. |
| R-DOWN-03 | Reuse proofs with view merging retry | `kumosql-analysis model_reuse.rs:prove`, `merge_derived` | proof `Unknown` first | "derived tables merged ... (view merging)" | returns the first `Unknown` | `kumosql-analysis` tests | `[provenance]` a second, different rule engine (merge_derived) beside `absorb_one`: C-05. |

## 3. Assumption entry points

An assumption is anything a `Proven` result depends on that the SQL text does not state. These are all of them at `61069cd`. "Surface" is where a caller can read it.

| ID | Entry point | Defined in | Recorded as | Surface | Checked by |
| --- | --- | --- | --- | --- | --- |
| A-01 | Declared `NOT NULL`, unique key, foreign key, column types in `ProverSchema` | `schema.rs` (`TableSchema`, `ForeignKey`) | `T.c is NOT NULL (declared)`, `(k) is unique in T (declared key)`, `T(c) references P(p) (declared foreign key)`, `T.c holds INT64 values (declared type)`; plus `DECLARED_FACTS_NOTE` when any `(declared` text appears | `EquivalenceResult.assumptions` | nothing. `Condition::check_sql` exists for the conditional path only. |
| A-02 | Unique key means NULL-equal ("primary key semantics") | `schema.rs` module doc | not recorded separately | schema docs | nothing; the bridge (section 11, P-06) is the first place that enforces it. |
| A-03 | Foreign key means set inclusion into the whole parent, `MATCH SIMPLE` | `schema.rs:ForeignKey` | FK text | assumptions | nothing |
| A-04 | `FLOAT64` values are never NaN | `canonical.rs:NAN_ASSUMPTION` | pushed by `push_not` and by `smt.rs:static_proof_with` | assumptions | nothing; missing in containment and difference surface (F-04) |
| A-05 | Runtime errors (division, overflow, cast) are not modeled; evaluation order not modeled | `canonical.rs:ERRORS_ASSUMPTION` | added to every native `Proven` and conditional proof, and to containment | assumptions | nothing; #96 treats it as "successful-results scope" |
| A-06 | `USING` columns have the same type on both sides | `canonical.rs:USING_ASSUMPTION` | pushed by `resolve_twj` | assumptions | nothing |
| A-07 | `x.c` reads table `x`, not a struct column `x` of a nearer schema-less table | `canonical.rs:QUALIFIED_ASSUMPTION` | pushed by `lookup` | assumptions | nothing |
| A-08 | User-defined routines are deterministic | `canonical.rs:ROUTINE_ASSUMPTION` | pushed by `smt.rs:nondeterminism` | assumptions | nothing |
| A-09 | Stable-per-query calls (`CURRENT_DATE`, `SESSION_USER`) return one value in both queries | `smt.rs:nondeterminism` | assumption text | assumptions | nothing |
| A-10 | Rows tied on an ordering break the same way in both queries | `smt.rs:SAME_TIE_BREAKING_ASSUMPTION` | assumption plus site, opt-in | assumptions | nothing |
| A-11 | Exact arithmetic: no rounding or overflow; undeclared operands are exact; evaluation order does not matter | `exact.rs` constants | assumptions, opt-in (`SmtOptions` only) | assumptions | nothing |
| A-12 | A masked Dataform expression compiles to the same SQL on both sides | `equivalence.rs:prove_parsed` | assumption | assumptions | nothing |
| A-13 | A key covering an ordering means no ties (also keys derived from `GROUP BY` and `DISTINCT`) | `tie_determinism.rs` | `TieReport::judged_assuming` | `check_query_ties` report and proof assumptions via `nondeterminism` | nothing |
| A-14 | Conditions found by search (not null, unique, foreign key) | `smt.rs:Condition` | `ProvenConditionally`, `conditions` with `check_sql` | `EquivalenceResult.conditions`; assumptions cleared | counting query for the caller |
| A-15 | Optional backend encodings (column types default to INT, strings by code point, `INT64` overflow checked) | `sqlsolver.rs:SQLSOLVER_ASSUMPTIONS`, `z3.rs:Z3_ASSUMPTION_*` | method and assumptions | `SmtEquivalenceResult.assumptions` | external solver controls |
| A-16 | Oracle agreement on synthetic data | `equivalence.rs:consult_oracle` | diagnostic only | diagnostics | never a proof |
| A-17 | Extended syntax: Spark/Calcite forms mean what the desugaring says | `ProveOptions::extended_syntax` | none | none | none; the option itself is the record (F-12) |
| A-18 | Table identity: lower-cased dotted name, unique suffix matches | `schema.rs:resolve_key` | none | none | nothing (F-02) |
| A-19 | A declared fact applies to the table the schema names, whatever the query's project or dataset spelling says | `schema.rs:resolve_key` | none | none | nothing (F-02) |
| A-20 | Contract facts admitted by a policy (pending #89) | `kumosql-contracts bridge.rs:ProverBridge::apply`, `notes` | written as A-01 facts; the policy text lives only in `notes()` | separate `ContractNotes` | admission (#84), not the prover |

## 4. Facts from Dataform config to the prover (#56 to #58)

Trace of one unique key, one non-null column, one merge key, one scoped row condition, one observation and one inferred fact from source to a prover decision. "Main" is `61069cd`. "Pending" cites the pull request branches read-only at the commits in section 11.

| Fact | Where it starts | Main: what reaches the prover | Pending #81 | Pending #84 | Pending #89 |
| --- | --- | --- | --- | --- | --- |
| `assertions: {uniqueKey}`, `uniqueKeys` | `.sqlx` config, `.js` action, or compiled graph | `loader.rs` (model build near L654) flattens `config.unique_key`, `assertions.unique_key`, `assertions.unique_keys` into `Model.unique_keys`. `prover_schema` registers each as an unscoped `unique_key`. | `AssertionClaim` per entry (text, span, unresolved) in `Model.assertion_scope.claims`. Flat lists unchanged. | Fact admission policy decides whether a claim counts. Not wired to the loader. | `ProverBridge::apply` writes only unscoped, null-safe unique facts. Pipeline facts bypass it. |
| `assertions: {nonNull}` | same | `Model.non_null`, then `not_null` in the schema | one claim per column | same | same |
| Incremental `uniqueKey` (the merge key) | top level of the config | Pushed into `Model.unique_keys` (`loader.rs` near L654 and L1393) and, for `declare`d sources, into `source_keys` (near L505). So `prover_schema` reports it as a declared unique key. | Separated: `AssertionScope.merge_key`, documented as "not an assertion; Dataform does not check it". The flat push is kept "as this crate has always read it". | n/a | n/a. The pipeline's own facts "enter as before and are not subject to the bridge's policy". |
| `assertions: {rowConditions}` | config | Kept in `Model.row_conditions` (strings); not in the prover schema. | `AssertionClaimKind::RowCondition` with the condition text | `RowPredicate` fact with `UnknownHandling::Permitted` | Carried, never converted (`CarryReason::RowPredicate`). |
| Scope filter on a fact | n/a (contracts only) | Absent. Every schema fact is unscoped. | n/a | Facts carry a scope filter | Scoped facts are carried, not written, so they cannot widen to every row. |
| Observations (a check passed) | n/a | Absent. Nothing reads assertion results. | Assertion action SQL kept (`StandaloneAssertion`), not its run result. | `Evidence`, `Observation` side table keyed by fact id. Stale, failed, wrong-scope, empty-population observations never verify. | Manifest `observations` trusted "exactly as far as the policy does". |
| Inferred facts | none | None. The prover derives nothing from queries into facts except search-time `Condition`s. | none | `FactGraph` derivations with minimal assumption sets | Derived facts convert like given ones; support is recorded as `Support::Derived`. |
| Disabled model or assertion | config `disabled` | `Model.disabled` is a bool; the facts still enter. | `DisabledState` (`Enabled`, `Disabled`, `Unknown`) | A disabled source is ignored | Disabled sources are ignored by admission. |

Reading: on `main` every declared fact is an unconditional premise, indistinguishable from an enforced warehouse key (finding F-03). The pending stack gives all the pieces to fix that (separate merge key, scopes, evidence, policies), but until the pipeline's own facts are lifted into the same representation, a project proof and a contract proof apply different standards (P-07, P-08).

## 5. Uniqueness checks compared

All places a "no two rows agree" fact, declared or derived, changes a verdict. The columns say what equality the check silently assumes. "Type guard" means a refusal when the compared types are undeclared or lossy.

| ID | Consumer | File and symbol | Source of uniqueness | Equality the consumer relies on | NULL | Type guard | Collation guard | Assumption text | Test |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| U-01 | Remove `LEFT JOIN` | `canonical.rs:removable_join` (`Left`) | Declared key, `ON` pins every key column with `=` | Comparison `=` between the child expression and the key column | `NULL` never matches, so key `NULL`s are harmless | **none** | **none** | `(k) is unique in T (declared key)` | `soundness.rs::declared_facts` (one positive pair) |
| U-02 | Remove `INNER JOIN` | `removable_join` (`Inner`) | Declared FK, child `NOT NULL`, parent key | same | FK child must be `NOT NULL` | **none** | **none** | FK and key texts | same |
| U-03 | Drop `DISTINCT` | `canonical.rs:group_by_and_distinct` | Declared key inside the projected columns of a single table | Grouping equality (`DISTINCT`) | Key is NULL-equal, so matches | not needed for FLOAT64 grouping; **none** for the STRING `COLLATE` case | **none** | key text | same |
| U-04 | Semi join from a grouped derived table | `join_rules.rs:unique_on`, `join_key_type` | `GROUP BY` or `DISTINCT` on exactly the compared columns | `=` on the probe, grouping on the derived table | `NULL` matches nothing | **yes**: both sides declared, equal, exact types only | none (but refuses `STRING` and `FLOAT64` outright) | `X and Y have the same T type (declared)` | `rules.rs` semi-join pair and near misses |
| U-05 | Tie determinism for windows and `LIMIT` | `tie_determinism.rs:check_query_ties`, `smt.rs:nondeterminism` | Declared key, or `GROUP BY` keys, or `DISTINCT` columns, covered by `ORDER BY`/`PARTITION BY` | Sort-peer equality (collation- and `-0.0`-aware in BigQuery) vs key equality | key NULL-equal | **none** | **none** | key basis text in `judged_assuming` | `features.rs::tie_detection`; `rules.rs::an_inner_limit_is_stable_when_it_orders_by_a_declared_key` |
| U-06 | Window or aggregate partition of a derived grain | `tie_determinism.rs` sources | `GROUP BY` of a CTE or subquery | grouping equality | NULL-equal | n/a | none | basis | `tie_determinism.rs` unit tests |
| U-07 | Conditional candidates | `smt.rs:candidates` | A search-time `Condition::unique` for joined columns | `check_sql` uses `GROUP BY` (grouping equality) | NULL-equal | none | none | condition text | `smt.rs` tests |
| U-08 | Counterexample generation respects keys | `search.rs` | declared unique keys, NOT NULL, FK | evaluator equality | n/a | evaluator only | none | none | `soundness.rs::proofs_survive_independent_search` |
| U-09 | Bridge conversion (pending #89) | `bridge.rs:classify` | Admitted unique facts | requires `Matching::NullSafe` and unfiltered scope | NULL-equal required | none | none | notes | pending tests |
| U-10 | Union pull-up key columns | `union_rules.rs:branch_keys` | outer `GROUP BY` of branch key expressions | grouping equality | NULL-equal | none | none | none | `rules.rs` near misses |

What stands out:

- U-01, U-02, U-03 and U-05 treat "declared unique" as if it implied "at most one match under `=`" or "no tie under the sort order". It implies neither when the compared types differ, when the comparison coerces `INT64` to `FLOAT64`, or when a column carries a collation (the schema has no way to say it).
- U-04 is the only consumer with a guard, and the guard is written for exactly this reason (comment in `semi_or_anti`: "Coercing an INT64 key to FLOAT64 ... can make two groups equal to the same probe value").
- No consumer states the matching rule it uses. Four different null conventions appear (U-01 relies on `=` dropping `NULL`; U-03 on grouping; U-04 on `=`; U-09 on `NullSafe`).

## 6. Runtime errors, NaN, closed queries, LIMIT and output schema

| ID | Topic | Behavior at `61069cd` | Where | Verdict impact | Gap |
| --- | --- | --- | --- | --- | --- |
| X-01 | Runtime errors and evaluation order | Not modeled. Added as `ERRORS_ASSUMPTION` to every native proof (the canonical path, the closed path, containment) and to conditional proofs. Reordering `AND`/`OR`, duplicating `BETWEEN` operands, hoisting expressions out of derived tables and `CASE` rewrites all rely on it. The `cannot_fail` guard protects only two rules: `ORDER BY` dropping (R-EXPR-13) and empty-subquery folding (R-REL-09). | `canonical.rs:ERRORS_ASSUMPTION`, `util.rs:cannot_fail` | A `Proven` result means equal on every database where both run, which #96 calls scoped | `[errors]` the assumption is listed but never checked, and not in `ProvenConditionally` results because `prove_parsed` clears assumptions (see F-06). |
| X-02 | Errors in closed queries | The bounded evaluator raises overflow and division errors, and `prove_closed` returns `None` on any error. So a closed proof requires both queries to run. | `closed.rs:prove_closed` | Closed proofs are the one place errors are modeled, in the narrow sense that an error is not a proof | none |
| X-03 | NaN | `NAN_ASSUMPTION` when `NOT (a < b)` becomes `a >= b` and when any filter pair is proved by the solver. The solver (`logic.rs`) is a total order. Closed queries have no floats. | `canonical.rs:push_not`, `smt.rs:static_proof_with` | `Proven` carries the assumption in these two paths | `[nan][untested]` confirmed missing in containment (F-04); difference surfaces have no assumption list; no test asserts the text. |
| X-04 | `-0.0` and `0.0`, NaN grouping | Not modeled. `DISTINCT`, `GROUP BY` and `ORDER BY` treat NaN and `-0.0` according to BigQuery; the prover treats equal expressions as equal and does not look inside. | n/a | Does not break structural rewrites; matters for U-03 and U-05 | `[lossy-eq]` not listed anywhere. |
| X-05 | `LIMIT` | Root `LIMIT` without `ORDER BY` blocks. Inner `LIMIT` blocks unless a key decides or `same_tie_breaking`. Root `ORDER BY ... LIMIT` over a non-unique order is **proven** with only a diagnostic ("rows tied on the ordering may be picked differently"). | `smt.rs:nondeterminism`, `smt.rs:prove_queries_within` | `Proven` for a root `LIMIT` pair is a claim about row sets before `LIMIT`; ties can pick different rows | `[ties]` confirmed (F-05); #129 says "a top-level LIMIT proof can carry a tie warning in diagnostics". |
| X-06 | Output schema | Arity and known, non-empty names are compared (`NotEquivalent` on mismatch). Types, exact case, nullability, nested layout and collation are not. Closed queries compare inferred types, including empty and all-`NULL`. `verifier_sql` cannot check declared schemas on empty or all-`NULL` results (stated in its doc). | `smt.rs:prove_queries_within`, `closed.rs`, `equivalence.rs:build_bag_verifier_sql` | Non-closed `Proven` does not certify result types. Canonical equality makes types equal in practice; the predicate and fact-using paths rely on it. | `[identity]` no test shows two canonical-equal queries with different types (none is known; none is ruled out). |
| X-07 | Closed queries needing floats, dates, strings functions | Not whitelisted: `closed_expr` allows `INT64`, `BOOL`, `NULL`, `STRING` literals, `+ - *`, comparisons, `AND`/`OR`/`NOT`, `IS NULL`. | `closed.rs:closed_expr` | Refusal, so `Unknown` | none |
| X-08 | Order | Bag comparison by default. `ignore_row_order = false` needs `ORDER BY` on both and equal canonical order; no total-order check. | `smt.rs:static_proof_with` | See R-GATE-11 | `[ties]` |

## 7. Where a rule can bypass a guard

Ranked. "Confirmed" findings were reproduced by running the pairs in section 12 against `61069cd`. Each lists a minimal pair, the owner area (suggested, per the #90 dispatch table; nothing here assigns anyone), and the state of the issue.

| ID | Priority | Finding | Minimal SQL or setup | Evidence | Suggested owner |
| --- | --- | --- | --- | --- | --- |
| F-01 | P0 | Join elimination (U-01, U-02), `DISTINCT` removal (U-03) and the foreign-key `LEFT`-to-`INNER` rewrite (R-REL-02) accept a declared key with no check that the compared types are equal and exact, and no way to see a collation. The schema has no collation field. Same family as #91. | Schema: `customers.id INT64` unique; `orders.cust FLOAT64`. Pair: `SELECT o.id FROM orders o LEFT JOIN customers c ON o.cust = c.id` against `SELECT o.id FROM orders o`. Two customers `2^53` and `2^53 + 1` both equal the same `FLOAT64`, so the left side has a duplicated row. Same with no declared types. With a `STRING` key, `SELECT DISTINCT k FROM customers` against `SELECT k FROM customers` proves although a `und:ci` collation would merge `A` and `a`. | **Confirmed**: status `Proven`, method `canonical`, only assumption `(id) is unique in customers (declared key)` (probes A, A2, B, F). Open as #91. | #91, #100 |
| F-02 | P0 | Table identity conflates projects and letter case. `schema.rs:resolve_key` accepts a registered key as a suffix of a longer query name, and every key is lower-cased. A fact declared for `sales.customers` is applied to `` `other-proj.sales.customers` `` and to `sales.Customers`. BigQuery table names are case-sensitive and projects are distinct namespaces. | Schema registers `sales.customers` unique on `id`. `SELECT o.id FROM `other-proj.sales.orders` o LEFT JOIN `other-proj.sales.customers` c ON o.cust = c.id` against `SELECT o.id FROM `other-proj.sales.orders` o` | **Confirmed**: `Proven` with the assumption `(id) is unique in sales.customers`, for the other project, for `sales.Customers`, and for `p2.sales.customers`. | #99 (names and bindings), #61 |
| F-03 | P0 | The pipeline's own facts reach the prover as unconditional premises, including the incremental merge `uniqueKey`, which Dataform does not check and which #81 itself says is not an assertion. Neither #84 nor #89 changes this: #89 states that pipeline facts "are not subject to the bridge's policy". | `config { type: "incremental", uniqueKey: ["order_id"] }`: `loader.rs` pushes `order_id` into `Model.unique_keys`; `prover_schema` then declares it unique, so a join on it can be eliminated and the proof lists only `(order_id) is unique in ... (declared key)`. | By inspection of `loader.rs` (L505 to L512, L654 to L660, L1393) and `pipeline_equivalence.rs:prover_schema`. Not run. | #56 to #58 owners, #96 (admission of project facts) |
| F-04 | P1 | The predicate solver assumes no `NaN`, but only the `smt.rs` path records `NAN_ASSUMPTION`. `containment.rs:stronger_filter` records canonical assumptions and `ERRORS_ASSUMPTION` only, and `DifferenceSurface` has no assumption list. | `check_containment("SELECT x FROM t WHERE a IS NOT NULL AND b = 1", "SELECT x FROM t WHERE a > 5 OR a <= 5")` | **Confirmed**: `Contained`, method `stronger filter over the same rows`, assumptions only `runtime errors ... are not modeled`. A row with `a = NaN, b = 1` is in the narrow result, not the broad one. The equivalence pair `a > 5 OR a <= 5` against `a IS NOT NULL` does list `FLOAT64 values are never NaN`. | #104 (shared predicate reasoning), #96 |
| F-05 | P1 | Root `ORDER BY ... LIMIT` over a non-unique order is proven with a diagnostic, while the same shape in a subquery is blocked. | `SELECT a FROM t WHERE x > 1 AND x > 2 ORDER BY b LIMIT 1` against `... WHERE x > 2 ORDER BY b LIMIT 1` | **Confirmed**: `Proven`, assumptions `FLOAT64 values are never NaN` and the errors line only; the tie note is a diagnostic. Wrapping the pair in a subquery gives `Unknown` with the hint. | #96, #102 |
| F-06 | P1 | A conditional proof is returned as `EquivalenceStatus::Unknown` with `assumptions` cleared. A caller that reads only `status` sees `Unknown`, which is safe; a caller that reads `conditions` loses the proof's other assumptions (NaN, errors, tie assumptions). | Probe Q: `LEFT JOIN` against `JOIN` with no schema | **Confirmed**: status `Unknown`, method `conditional canonical proof`, `assumptions` empty, two conditions. Documented in #129. | #106 |
| F-07 | P1 | Join elimination has no type guard while the semi-join rule next to it does (U-01 against U-04). Two implementations of "at most one match" diverge, so the weaker one decides. | See F-01 and `join_rules.rs:semi_or_anti` | By inspection; the semi-join near-miss tests exist, no equivalent for U-01. | C-01 |
| F-08 | P1 | Exploratory-policy and contract-only facts become plain schema entries when written by `ProverBridge::apply` (pending #89). A direct library caller gets `EquivalenceStatus::Proven` listing `(declared key)` and `DECLARED_FACTS_NOTE`; the policy and the "exploratory: a suggestion, not an established premise" line exist only in the separate `ContractNotes`. Tests assert the notes, not the verdict. | `bridge.apply(&mut schema)` under `SelectionPolicy::exploratory()` then `prove_equivalent` with that schema | By inspection of `bridge.rs` and `tests/bridge.rs` at `7ae29bb`. Not run. | #89 owner, #96 ("never silently retry a weaker mode with stronger inputs") |
| F-09 | P2 | `lookup` attributes an unqualified name to a lone schema-less source only at the root scope; inside a subquery it records `unresolved` and continues. Unresolved names that match no alias do not refuse. They only turn off `absorb`/`eliminate_joins`. The names are compared as written. | `SELECT x FROM (SELECT x FROM t)` forms where `x` is unresolved in the inner scope | By inspection (`canonical.rs:lookup`, `check_unresolved`, `norm_select`). | #99 |
| F-10 | P2 | Backend assumption strings overclaim or underreport. `Z3_ASSUMPTION_STRINGS` asserts "no column carries a COLLATE" although the input cannot say. `SQLSOLVER_ASSUMPTIONS` has no NaN, collation or `NULL`-order line, and treats untyped columns as `INT`. SQLSolver is called with neither `ignore_row_order` nor `compare_names`. | `prove_equivalent_with_backend(..., Backend::Sqlsolver, ...)` on `SELECT a AS x` against `SELECT a AS y` | By inspection of `sqlsolver.rs` and `z3.rs`. Auto mode sends only pairs the native prover did not refute, so the name case is only reachable with `Backend::Sqlsolver`. | #106, #114 |
| F-11 | P2 | `containment.rs` returns no `timed_out` and no `conditions`, and `ContainmentResult::assumptions` omits tie, routine and stable-call assumptions that `prove_queries` would list. | `check_containment` with `RAND()` or a `LIMIT` | By inspection of `containment.rs` (`prove_contained` delegates to `prove_queries` for the equal case only). | #96 |
| F-12 | P2 | `ProveOptions` cannot enable `exact_arithmetic`; only `SmtOptions` can. `extended_syntax` changes the language the proof is about but is recorded nowhere in the result. | n/a | By inspection of `equivalence.rs:ProveOptions::smt`. | #96 |
| F-13 | P3 | Docs drift: `lib.rs`, `sqlsolver.rs` and `z3.rs` name `kumosql prove-sql-sqlsolver`, which does not exist in `kumosql-cli`. `docs/rewrite-rules.md` correctly says the backends are library modules. | n/a | `grep prove crates/kumosql-cli/src` finds no command. | docs |

## 8. Consolidation candidates

Ranked by risk removed per unit of change. Owners are suggestions from the #90 dispatch table. "Keep behavior unchanged" holds for this audit; each item changes behavior only where a guard is added, and each should land with its own tests.

| ID | Rank | Candidate | Why | Minimal SQL | Suggested owner |
| --- | --- | --- | --- | --- | --- |
| C-01 | 1 | One "at most one match" check used by join elimination (U-01, U-02), the semi join (U-04), `DISTINCT` removal (U-03) and key-based tie decisions (U-05): given a key, a comparison and both sides' types, say whether two distinct keys can match one probe | Four consumers, one guard. The semi join's guard is the model. | `orders.cust FLOAT64` against `customers.id INT64` unique (F-01) | #100 (equality, injectivity, information loss); #91 (the false proof) |
| C-02 | 2 | One table identity: a typed key (project, dataset, table, case rule) shared by `ProverSchema`, `Canon.aliases`, `Condition`, contracts, and the pipeline | Today four spellings are lower-cased and suffix-matched independently (`schema.rs`, `canonical.rs:resolve_factor`, `bridge.rs:resolve`, `compare.rs`). | `other-proj.sales.customers` against `sales.customers` (F-02) | #99 |
| C-03 | 3 | One place that records the assumptions of the predicate solver, so every caller gets `NAN_ASSUMPTION` (and any future one) automatically | The solver is called from `smt.rs`, `containment.rs` and `difference_surface.rs` (and `kumosql-mcp` `rows.rs`), and only the first records NaN. | F-04 pair | #104 |
| C-04 | 4 | Fold the pipeline's declared facts and the contract facts into one admitted-fact representation before `ProverSchema` is built | F-03 and F-08: the same prover accepts facts under two standards. | incremental `uniqueKey` (F-03) | #54 to #58 owners, #106 |
| C-05 | 5 | Merge `kumosql-analysis model_reuse.rs:merge_derived` into the canonicalizer's `absorb_one` | A second derived-table merger exists to retry proofs; its rules are not covered by the prover's tests. | `SELECT f(d.c) FROM (SELECT x AS c FROM t WHERE p) d WHERE q(d.c)` | #113 |
| C-06 | 6 | One definition of "no ties" for `LIMIT`, windows and order-dependent aggregates, applied to root and inner `LIMIT` alike | `tie_determinism.rs`, `volatile.rs:order_decides` and `nondeterminism` each decide a slice. Root `LIMIT` is exempt (F-05). | F-05 pair | #102, #110 |
| C-07 | 7 | One status vocabulary: unconditional, scoped, conditional, witnessed difference, unresolved, carried by `EquivalenceResult`, `SmtEquivalenceResult` and `ContainmentResult` | Three result types map three ways (#129 section "Reading the existing Rust results"). | `ProvenConditionally` mapped to `Unknown` (F-06) | #96 |
| C-08 | 8 | One backend assumption table with the fragment, encoding and model of each backend | F-10. | n/a | #106 |
| C-09 | 9 | One `NULL` convention for uniqueness (`Matching`) used by schema keys, `unique_on` and conditions | Section 5. | `SELECT DISTINCT` on a nullable key against the same without it | #54, #100 |

## 9. Untested paths

"Untested" means no test asserts the behavior; tests named in section 2 were read. Search terms used are in section 12.

| ID | Path | What is missing |
| --- | --- | --- |
| G-01 | Declared-key join elimination near misses (R-REL-02, R-REL-03, R-REL-12) | No test with a nullable FK column, a partially pinned composite key, a non-unique parent, differing declared types, or a `STRING` key. The positive pair is `soundness.rs::declared_facts`. Pending #89 adds three near-miss tests for the bridge only (`a_foreign_key_alone_does_not_change_a_left_join`, `a_nonunique_parent_is_not_promoted_to_a_key`, `a_filtered_inclusion_is_not_promoted_to_a_foreign_key`). |
| G-02 | `NAN_ASSUMPTION` | No test reads the assumption text or checks that a solver-proved filter pair lists it. Nothing for containment. |
| G-03 | `ROUTINE_ASSUMPTION`, stable-call assumption | `volatile.rs` tests scan; no proof-level assertion. |
| G-04 | `QUALIFIED_ASSUMPTION`, `USING_ASSUMPTION` | `USING` is covered by `coverage.rs` for results, not for the assumption. |
| G-05 | `merge_limited_projection` | No test asserts the step fires or that the near misses (outer filter, aggregate, subquery) stay apart. |
| G-06 | Strict-function list in `nullness` | No per-function test of `ABS`, `CONCAT`, `SPLIT`, `REPLACE`, `SAFE_DIVIDE`, `DIV` and the others in the list. |
| G-07 | Root `ORDER BY ... LIMIT` with tied keys | The diagnostic is not asserted anywhere. |
| G-08 | `count_not_null` outside projection and `HAVING` | `QUALIFY` and `ORDER BY` are skipped by design; no test pins that. |
| G-09 | Reserved alias names | `canonical.rs:precheck` refusal. |
| G-10 | Table identity | `schema.rs` test pins ambiguous suffixes only. No test for longer query names, project qualification or case. |
| G-11 | `ProveOptions` against `SmtOptions` | No test that `ProveOptions` cannot reach `exact_arithmetic`. |
| G-12 | `prove_parsed` clearing assumptions for conditional proofs | Not asserted. |
| G-13 | SQLSolver and Z3 with a schema whose column carries a collation or `FLOAT64` | Refused or INT-typed; no test. |
| G-14 | `lift_subqueries` verification by the same canonicalizer | Failure of the check is not tested with a canonicalizer-sensitive case. |

## 10. Resolution inventory for #99

For the typed relational plan with stable bindings. Everything the prover resolves, how, and what a replacement must preserve or refuse. "Barrier" is how the current code stops at a construct it does not model. Rows marked (corrected) replace statements that were wrong at `61069cd`. The sources they describe are unchanged at `e9cc5cc`, apart from the join-rule changes in section 13.

| ID | What is resolved | Where | Current behavior | Hazard | Barrier today | #99 must |
| --- | --- | --- | --- | --- | --- | --- |
| N-01 | CTE names | `canonical.rs:inline_ctes`, `substitute_ctes` | Bottom-up, lower-cased, later CTEs see earlier ones. Names with a dot or a quoted dot skip. | Shadowing across nested `WITH` handled by order; a CTE read twice is duplicated | `Unsupported`: recursive, repeated name, `FOR SYSTEM_TIME` | Keep bindings per CTE, not by copying |
| N-02 | Table identity | `schema.rs:resolve_key`, `TableName::key`, `canonical.rs:resolve_factor` | Lower-case dotted, unique suffix either direction | Cross-project and letter-case conflation (F-02) | none | Typed project, dataset, table, case rule; never accept a shorter registered name for a longer query name |
| N-03 | Table aliases | `resolve_factor` | Every table, derived table and nested alias becomes `__aN`, numbered in resolution order, renamed to `__tN` in canonical order | Alias reuse in subqueries | `Unsupported` for an aliased parenthesized join | One binding id per source, stable across normalization |
| N-04 | Column qualification | `lookup` | Known columns resolve to one source; schema-less single source resolves only at the root scope; ambiguity is `Unsupported` | A name that exists in two scopes; `x.c` where `x` is a struct | `unresolved` list, `QUALIFIED_ASSUMPTION` | Distinguish "missing schema" from "known types" (spec of #99) |
| N-05 | `USING` columns | `resolve_twj` | Becomes an `ON`; merged column recorded in `Scope.using` (`COALESCE` for `FULL`) | Type equality assumed (A-06) | `Unsupported` unless the left side is certain | Make the merged column a first-class output |
| N-06 (corrected) | Star expansion | `expand_star`, `resolve_wildcard_options` | Only a plain `*` or `alias.*` (no `EXCEPT`, no `REPLACE`) becomes the declared column list, and only for a select with one FROM item, no joins, an aliased base table and a non-empty duplicate-free schema column list. It records `<table> has exactly its declared columns (declared)`. Any other star keeps its written form: `EXCEPT` names are lower-cased and `REPLACE` expressions resolved, not expanded. An unqualified `*` over a `USING` join, and a `REPLACE` alias named in `GROUP BY`, `HAVING`, `QUALIFY` or `ORDER BY`, are refused | Schema drift, duplicates; a star kept as written has no column list for ordinals or output names | stays `*`, which disables join elimination and skips the name check | Expand every star form once against a resolved binding and record the schema it used. The AST still carries no spans. An opt-in sidecar, `kumosql_sql::source_map` (`parse_query_with_spans`, #147), maps nodes of one parse to byte ranges. The prover does not use it: the shadow plan's `span` is always `None` (#142). Until a plan binds to the sidecar, a replacement cannot point at the original occurrence |
| N-07 (corrected) | Output names, select aliases and ordinals | `output_columns` (name check), `resolve_group_key`, `resolve_alias_refs`, `ordinal` (resolution) | Two separate mechanisms. The name check reads each plain select item's explicit alias or implicit column name (`t.x` gives `x`), lower-cased. An unaliased expression is `""`, and any star or pipe syntax makes the whole list `None`. Arity and names are compared only when both sides are known, names only when every output on both sides is named, and a set operation takes its left branch. Resolution replaces select aliases in `GROUP BY`, `HAVING`, `QUALIFY` and `ORDER BY` (refusing an alias that may also be a column) and ordinals in `GROUP BY` and `ORDER BY` only. An ordinal that does not name a plain select expression is refused | Exact case lost; anonymous outputs have no name and switch the name check off; an ordinal indexes the select items, not the output columns. By inspection, `SELECT *, x ... ORDER BY 2` reads `x` while BigQuery's second output column is the star's second column, because the star is expanded later in `norm_select`. Not run | `None` skips the arity and name checks; alias ambiguity is refused | Carry exact case, generated names and the ordinal to output-position map. Refuse an ordinal when a star precedes it |
| N-08 (corrected) | Correlated references | `lookup`, `lookup_status` | Two paths. A qualified `x.c` binds to the nearest enclosing FROM item written or aliased `x`, scanning scopes from inner to outer. The scan stops where a nearer scope surely has a column `x`, and it records `QUALIFIED_ASSUMPTION` when it passed a schema-less source that could hold a struct column `x`. An unqualified name binds to a known column of the nearest scope that has one. A lone schema-less source is chosen only when it is in the outermost scope (`depth == 0`) | A qualified outer name is accepted on an assumption, not a check. An unqualified correlated name seen from a schema-less scope is `unresolved` and kept as written | `unresolved` list, `QUALIFIED_ASSUMPTION` | Explicit correlated binding that keeps "resolved", "resolved under assumption" and "unresolved" apart |
| N-09 (corrected) | `lift_subqueries` correlation test | `lift_subqueries.rs:correlated` | A candidate is correlated only if a qualified name `x.c` in it has a first part (case-insensitive) equal to an outer or sibling alias that nothing in the candidate introduces. "Introduces" means any table-factor alias, unaliased table base name or CTE name found anywhere in the candidate's subtree, wherever it sits. A bare column counts only in a select with no FROM. `names_in` is a different check: the table-name parts and CTE names a new CTE could capture or be captured by. `verified` then re-canonicalizes, and accepts the lift when the canonicalizer cannot read the query | Subtree shadowing, by inspection (not run): an inner alias of the same name in any nested subquery hides an outer reference from the test, and an unqualified outer column in a subquery with a FROM is not seen. `verified` may still reject the lift | `correlated_subquery` diagnostic | Decide correlation by scope bindings (#99), not by names collected over a subtree |
| N-10 (corrected) | Join side nullability | `canonical.rs:null_supplied`, `smt.rs:slots_select` | `null_supplied` returns one set per select: the aliases some outer join in it can null-extend. `slots_select` withholds `WHERE` facts from that whole set. For each `ON` slot it instead takes the aliases seen so far in the join chain minus those an earlier join already null-extended, with an empty nullable set. `HAVING` and `QUALIFY` get no facts | Nullability depends on the node, not the binding: the same alias is non-null in its own `ON`, null-extended in a later `ON` and in `WHERE`. A per-select set and a per-chain list are two partial encodings of it | none | One nullability annotation per binding and plan node. The shadow plan carries `Nullability` (`NonNull`, `MaybeNull`, `Extended`) per expression, and no verdict path calls it yet (#142) |
| N-11 | Types | `ProverSchema.types`, `schema.rs:base_type` | Declared type names (aliases normalized); `join_key_type` allows a fixed list | No collation; no nested layout; types only through declared facts | declared types only | Typed descriptors, known vs unknown (#100) |
| N-12 | Aggregate and window recognition | `volatile.rs:is_aggregate_call`, `util.rs:contains_aggregate`, `contains_window` | By function name; subqueries skipped | User-defined aggregates | `ROUTINE_ASSUMPTION` | Operator table |
| N-13 | Project and environment identity of upstream models | `kumosql-refactor pipeline_equivalence.rs:expand` and `inlined` | `pipeline.resolve(name)` then inline as derived tables | Same-name models in different environments | `None` for opaque or incremental upstreams | Explicit environment binding |
| N-14 (corrected) | Query parameters and system variables | `canonical.rs` (`Expr::Parameter`, `precheck`), `kumosql-sql ast.rs:Parameter` | `@name` and `@@name` carry their name. A `?` is `Parameter::Positional` with no index. The canonicalizer treats every parameter as an opaque constant and reserves `__pN` for its own placeholders. Nothing refuses a `?` or binds it to a position | Two `?` compare equal as expressions, so sorting or de-duplicating conjuncts (R-EXPR-05) can change which supplied value each `?` receives. By inspection (not run), `b = ? AND a = ?` and `a = ? AND b = ?` canonicalize alike and `a = ? AND a = ?` can collapse. A same-named parameter bound to different values on the two sides is a separate binding question that the result does not record | none | Declare a binding set per side. Give each `?` its text-order ordinal and refuse any rewrite that reorders or merges them |

Other resolvers in the repository, not audited here: `kumosql-eval` (`database.rs`, `engine.rs`), `kumosql-types` (`infer.rs`), `kumosql-pipeline` (`lineage.rs`, `sqlx_config.rs`), `kumosql-analysis` (`sqlutil.rs`). #99 should decide whether the plan replaces or sits beside them.

## 11. Pending pull requests (read-only trace)

**This section describes code that is not on `main`.** It was read from remote branches without checking them out, building them or commenting on them. Every claim cites a pinned commit; if a branch moved, re-check. #81 and #89 report passing their own tests; this audit did not run them.

| PR | Branch | Pinned commit | Base | State at read |
| --- | --- | --- | --- | --- |
| #81 (closes #56) | `feat/assertion-scope-loading` | `8cbf0ce6` | `main` | open, not draft |
| #84 (closes #57) | `feat/fact-admission` | `098cce9f` | `feat/facts-crate` (#80) | open, not draft, stacked |
| #89 (closes #58) | `feat/contracts-prover-bridge` | `7ae29bbd` | `feat/fact-admission` (#84) | open, not draft, stacked |
| #129 (closes #96) | `docs/96-semantic-contract` | `d05cdcfe` | `main` | open, not draft; docs and one integration test only |

| ID | Trace | Observation | Impact on this audit |
| --- | --- | --- | --- |
| P-01 | #81 `Model.assertion_scope` | Keeps every claim as written with its span and an `unresolved` reason; separates the merge key; a non-object `assertions` becomes an unresolved `Block` claim. The prover is untouched. | Resolves the information loss behind F-03, but only for consumers that read `assertion_scope`. |
| P-02 | #81 `loader.rs` | The flat `Model.unique_keys` still receives the merge key ("kept as this crate has always read it"). | F-03 stands after #81. |
| P-03 | #84 `EvidenceTable` | Side table keyed by fact id, outside identity: origin, enforcement, expiry, observations (fact checked, snapshot, time, population). | Gives the vocabulary of section 4. |
| P-04 | #84 `admit` | Policies strict, contractual, snapshot, exploratory. Derived facts inherit premises' outstanding assumptions. `authorizes(id)` is true only for an admitted fact with an assumption-free alternative under a non-exploratory policy. Expired, disabled, failed, mismatched, stale, inconclusive and vacuous evidence never counts as verification. | Defines "authorized" for #96. |
| P-05 | #84 `consistency` | Bounded, one-sided conflict and vacuity detection. | Not used by any prover rule yet. |
| P-06 | #89 `ProverBridge::classify` | Converts only unscoped non-null, unscoped null-safe unique and unscoped inclusion (child and parent). Everything else is carried or excluded. A foreign key does not imply a unique parent. | Fixes U-09 correctly; note the prover's own unique-key meaning (A-02) is now the contract. |
| P-07 | #89 `ProverBridge::apply` | Writes converted facts into the same `ProverSchema` the prover reads; registers an unknown table as a new table; an ambiguous suffix is left unresolved. | After `apply` a contract fact and a Dataform declaration are indistinguishable to the prover (A-20, F-08). |
| P-08 | #89 `notes()` | Residual assumptions and exclusions as text, plus `ContractNotes` in MCP and `PipelineResult.excluded_contracts`. Under the exploratory policy every note says it is a suggestion. | The only place the policy survives. A library caller who skips `notes()` loses it. |
| P-09 | #89 `schema.rs` doc | Adds a doc comment on `ForeignKey`: inclusion into the whole parent, no uniqueness claim. Code unchanged. | Aligns with R-REL-03 (uniqueness comes from `unique_keys` only). |
| P-10 | #89 `compare.rs` | Foreign keys become an offered fact kind in `find_needed`; `contract_facts_not_used` lists the rest. | Extends R-DOWN-02. |
| P-11 | #89 docs | States that pipeline facts "enter as before and are not subject to the bridge's policy; lifting them into the same representation is separate work", and that `consolidate` and `shared_models` still use `prover_schema(pipeline)` without contracts. | Source of F-03 and C-04. |
| P-12 | #129 `docs/equivalence-contract.md` | Decision table with five outcomes, four input modes, and an explicit mapping of existing statuses. Names the same collation (`A`, `a` under `und:ci`) and `INT64` collapse (`2^53`, `2^53 + 1`) cases and requires refusal (#91, #100). | Agrees with F-01, F-04 (it says containment has no timeout or conditions field), F-05 and F-06. Section 3's A-05 ("errors") is what #129 calls "successful-results scope". |

Prover-touching pull requests not traced: #125 (scoped row conditions, `logic.rs`, `containment.rs`, `smt.rs`), #126 (inclusion rewrites, `canonical.rs`, new `inclusion_rules.rs`), #127 (functional dependencies, `smt.rs`, `tie_determinism.rs`) and #128 (join coverage). They are based on `feat/contracts-prover-bridge` or `feat/fact-propagation` and will change the rule tables in section 2. Re-run this audit's greps after they land.

## 12. Reproduction and observed results

Everything here is offline. No warehouse, no external solver, no network.

Focused test command and result at `61069cd`:

```text
cargo test -p kumosql-prover --offline
```

All eight test binaries and the unit tests passed (216 tests: 108 unit, 10 `coverage`, 23 `exact_and_timeout`, 11 `features`, 4 `prover_canary`, 25 `rules`, 20 `soundness`, 15 `z3_backend`; the real-Z3 tests skip without a `z3` executable). The run took a few minutes of compilation on a loaded machine and about five seconds of test time.

Probes behind the **confirmed** findings were temporary integration tests that call `prove_equivalent`, `check_containment` and `canonicalize_sql`, were run once, and were deleted; they are not part of this change. To reproduce, put each pair below in a scratch test of `kumosql-prover` using `ProveOptions { schema: Some(..), counterexamples: false, ..Default::default() }`:

| Probe | Schema | Left | Right | Observed |
| --- | --- | --- | --- | --- |
| A | `orders(id INT64, cust FLOAT64)`; `customers(id INT64, name)` unique `id` | `SELECT o.id FROM orders o LEFT JOIN customers c ON o.cust = c.id` | `SELECT o.id FROM orders o` | `Proven`, `canonical`, assumption `(id) is unique in customers (declared key)` |
| A2 | same, no types | same | same | same |
| B | `orders(id, k STRING)`; `customers(k STRING, name)` unique `k` | `SELECT o.id FROM orders o LEFT JOIN customers c ON o.k = c.k` | `SELECT o.id FROM orders o` | `Proven` |
| F | as B | `SELECT DISTINCT k FROM customers` | `SELECT k FROM customers` | `Proven` |
| C | none | `check_containment("SELECT x FROM t WHERE a IS NOT NULL AND b = 1", "SELECT x FROM t WHERE a > 5 OR a <= 5", None)` | | `Contained`, only the errors assumption |
| D | none | `SELECT x FROM t WHERE a > 5 OR a <= 5` | `SELECT x FROM t WHERE a IS NOT NULL` | `Proven`, lists `FLOAT64 values are never NaN` |
| E | none | `SELECT a FROM t WHERE x > 1 AND x > 2 ORDER BY b LIMIT 1` | `SELECT a FROM t WHERE x > 2 ORDER BY b LIMIT 1` | `Proven`; the tie note is a diagnostic |
| E2 | none | `SELECT a FROM (SELECT a FROM t ORDER BY b LIMIT 1) WHERE a > 1 AND a > 2` | same with `WHERE a > 2` | `Unknown`, blocked, hint shown |
| N | none | `SELECT a FROM t LIMIT 1` | same | `Unknown` |
| Q | `orders(id, customer_id)`, `customers(id, name)` | `... LEFT JOIN customers c ON o.customer_id = c.id` | `... JOIN customers c ON o.customer_id = c.id` | `Unknown`, method `conditional canonical proof`, empty `assumptions`, 2 conditions |
| I-1 | `sales.orders`, `sales.customers` unique `id` | `SELECT o.id FROM sales.orders o LEFT JOIN sales.customers c ON o.cust = c.id` | `SELECT o.id FROM sales.orders o` | `Proven` (control) |
| I-2 | same | the same pair over `` `other-proj.sales.orders` `` and `` `other-proj.sales.customers` `` | | `Proven` with `sales.customers` as the key's table |
| I-3 | same | I-1 with `sales.Customers` | | `Proven` |
| I-4 | same | I-1 with `` `p2.sales.customers` `` | | `Proven` |

Commands used to build the inventory (run from the repository root; all read-only):

```text
grep -rnE "\.step\(" crates/kumosql-prover/src/canonical.rs crates/kumosql-prover/src/canonical/
grep -rn "NAN_ASSUMPTION\|ERRORS_ASSUMPTION\|ROUTINE_ASSUMPTION\|USING_ASSUMPTION\|QUALIFIED_ASSUMPTION" crates
grep -rn "unique_keys\|key_within\|unique_key_map" crates --include=*.rs
grep -rn "filter_equivalent\|equivalent_3vl\|never_true\|disjoint(" crates --include=*.rs
git diff origin/main origin/feat/assertion-scope-loading -- crates/kumosql-pipeline/src/loader.rs
git show origin/feat/contracts-prover-bridge:crates/kumosql-contracts/src/bridge.rs
git fetch origin pull/129/head && git show FETCH_HEAD:docs/equivalence-contract.md
```

Unsupported or not checked here: any rule behavior on pull requests #125 to #128; running pending branches; the evaluator (`kumosql-eval`) as a counterexample oracle against real BigQuery; Unicode collation, which no code in the workspace implements.

## 13. Update after #130, #136, #137 and #145

Sections 1 to 12 stay the `61069cd` snapshot. This section lists what four merged pull requests changed on `main` (all merged by `f847b81`), read from the merged diffs, their descriptions and the tests they add. Nothing was built or run for this update, so test counts below are the pull requests' own reports. Each row names the affected IDs; the rows in sections 2 to 9 were not edited.

| PR | Merge | Affects | What changed | Not changed |
| --- | --- | --- | --- | --- |
| #130 (closes #91) | `2705d13` | R-REL-02, R-REL-03, R-REL-14, U-01, U-02, U-04, F-01, F-07, C-01, G-01 | One private comparison guard (`join_comparison`) now serves `LEFT` join removal, `LEFT` to `INNER` by foreign key, `INNER` removal and the grouped or distinct semi join. Both key operands must be declared base columns of the same exact type (`INT64`, `NUMERIC`, `BIGNUMERIC`, `BOOL`, `DATE`, `DATETIME`, `TIME`, `TIMESTAMP`). `STRING`, `FLOAT64`, computed operands, casts, mixed or missing types and NULL-safe comparisons are declined. Operands are checked at resolution time, before normalization can erase a coercion. Every semi-join `ON` conjunct must pass. A nested join no longer counts as preserved. Repeated foreign-key columns consume one `ON` pair each. The semi-join assumption now reads `join columns X and Y have the same T type (declared)`. New offline tests: `join_comparisons.rs`. Schemas without both types lose these proofs | `DISTINCT` removal over a declared key (R-REL-12, U-03) and key-based tie decisions (U-05) have no such guard. By inspection the `STRING` probe F is unchanged. The anti join keeps its marker test with no uniqueness requirement. Table identity (F-02) is untouched |
| #136 | `85d46a9` | R-EXPR-01, R-EXPR-02, R-LOGIC-01, R-LOGIC-02 | Canonical pruning of conditional results and the predicate solver's scalar-conditional splitting share one conservative test. A conditional is pruned or split only when its non-NULL results are one identical expression or all known `INT64`. Otherwise it stays intact or opaque. Unreachable branches that supply a typed `NULL`, `COALESCE` tails and nested coercion boundaries are kept. `IF(TRUE, int_col, float_col)` can no longer be read as the integer column. New tests: `conditional_coercion.rs`. Some safe proofs are lost, for example untyped `COALESCE(a,0)>0` against `a>0` | Simple `CASE` operand coercion, the optional backends and the evaluator are outside it. The evaluator still returns the selected value directly, so generated counterexamples can miss mixed-type behavior (R-SEARCH-01). A general resolved type and collation model remains open (#100) |
| #137 | `7dbaa9b` | R-REL-15, R-REL-11 | Anti-join conversion declines a derived table whose `GROUP BY` is not a plain list of expressions (`ROLLUP`, `CUBE`, `GROUPING SETS`, `()`, `ALL`), because those add a total row with `NULL` keys that no input row produces. `existence_only` drops only a plain, non-empty grouping list. Test: `rules.rs::an_anti_join_never_drops_a_grouping_that_adds_rows_of_its_own` | The semi-join path and R-REL-11 (grouping to `DISTINCT`) already skip these forms |
| #145 | `785877e` | R-LOGIC-01, R-LOGIC-02, R-LOGIC-05 | The predicate solver no longer joins equality chains across comparison domains. It uses transitive equality between distinct symbolic terms only when both have declared exact numeric facts. Otherwise each pair has its own symmetric equality atom, which keeps NULL guards, negation and conjunct dropping. `f=x AND f=y` with `FLOAT64` `f` and `INT64` `x`, `y`, and the `COLLATE(f,'und:ci')` case, now return `Unknown` with the static proof isolated. New tests: `equality_domains.rs`. Uniform `STRING` or `FLOAT64` chains lose proofs without facts. The pinned canary floors (37 of 49 standard, 43 of 49 extended) are reported unchanged | Comparisons with literals, ordering, lossy arithmetic, `NaN` and general collation semantics are not modeled (R-LOGIC-04). Added to `docs/equivalence-contract.md` |

Findings after these four. F-07 is resolved for join elimination by the shared guard. F-01 is partly addressed: the join-elimination class is guarded, the `DISTINCT` class is not, and no collation can be declared. C-01 is partly done: join elimination and the semi join share `join_comparison`, while `DISTINCT` removal and tie determination do not. G-01 now has near-miss tests for the join and foreign-key rules, but none for `DISTINCT` removal or `STRING` keys. F-02 to F-06 and F-08 to F-13 are not affected by these four. F-04 and F-11 (containment) were later addressed in part by #139, see the next paragraph.

Later merges in this audit's scope, outside the four above. #139 guards the containment `stronger filter over the same rows` rule against root `LIMIT`, `OFFSET`, blocking nondeterminism and a window above the filter, lists the equality gate's tie, routine and stable-call assumptions, and always records `FLOAT64 values are never NaN`. So the F-04 probe C no longer reports only the errors assumption, and F-11 is partly closed. Containment still has no `timed_out` or `conditions` field. #147 adds the opt-in source span sidecar (N-06). #84 (fact admission), #131 and #132 are merged but do not change a prover rule listed here.

State of the pull requests that section 11 called pending, at this update. #81, #84 and #129 are merged, as are #125, #128 and #133 (this audit). #89, #126 and #127 are open. Section 11's pinned commits still describe what was read at the baseline.
