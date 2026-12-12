# Static inventory of successful verdict paths (#179)

Research only. This directory records where `kumosql-prover` can return a successful equivalence verdict, and what each of those places relies on. It does not change any verdict, test, benchmark, CI job or dependency. Deleting the directory removes it.

It is a static reading of the source at `origin/main` `15aa16d`. The dynamic measurement of which proofs on the four-mode benchmark have an independent proof path is #177, and it is separate. Nothing here was built or run against SQL. Statements marked "by inspection" were not confirmed by execution.

## Files

- `inventory.json` is the machine-readable inventory: token vocabulary and excluded spellings, test scope, classified occurrences, the trust base outside the scanned crate, gate and rule helpers (pinned or not), route functions with digests, paths with obligations and Lean correspondence, and exclusions.
- `check_inventory.py` is the offline drift check. It uses only the standard library, reads files and writes nothing.
- `test_check_inventory.py` holds the positive and negative controls. Each test works on a temporary copy, so no tracked file is edited.

## Run

From the repository root, with Python 3.10 or later:

```sh
python -B -I experiments/verdict-inventory/check_inventory.py         # exit 0 = no drift, 1 = drift, 2 = unreadable
python -B -I experiments/verdict-inventory/check_inventory.py --dump  # every token occurrence, one JSON object per line
python -B -I experiments/verdict-inventory/check_inventory.py --dump-routes  # current route-function digests
python -B -I experiments/verdict-inventory/test_check_inventory.py    # 50 controls
```

The suite copies source files into temporary directories; it does not modify the checkout. The scanner recognizes standalone raw-string module paths, including hash delimiters. It refuses stacked path overrides, split markers, escaped ordinary paths and ambiguous external module targets instead of guessing. It conservatively rejects `cfg_attr` even for unrelated attributes. Mixed item/attribute lines clear pending test exemptions. This remains a layout-sensitive text check, not Rust name resolution.

## Three things kept apart

- **Occurrence**: a line of non-test source that uses the verdict vocabulary, identified by file, enclosing item, line text and token. An exact next-line match can tell identical lines apart. Line numbers are not stored.
- **Route function**: a function between a public entry point and a success status, or a whole gate file (`*`). Its code, signature included, is pinned by SHA-256 with comments removed, literal contents kept and every whitespace run collapsed to one space, because a new stage, swapped inputs or a skipped gate can change what a success means without adding a success line.
- **Path**: one route from a public entry point to a success status. One terminal line can end several paths (`OCC-SMT-STATIC` ends VP-03 and VP-04), and one path rests on many rules.
- **Obligation**: a semantic claim a path relies on, linked to rows of `docs/prover-rule-audit.md` where they exist. A Lean correspondence label belongs to an obligation. A path's label is derived from all of its obligations, inherited ones included. It is `exact` only if every obligation is, and `absent` only if none corresponds. So one lemma never makes a path more than `partial`.

## The check caught real drift while this was written

The inventory was first written against `a1dd04e`. Before it was finished, #127 (functional-dependency grouping and ties) and #89 (the contracts prover bridge) merged. Against the new `main` `9eaa6ff` the check exited 1 with four problems:

- the predicate path's success line changed (UNCLASSIFIED and STALE);
- two anchors had moved: the nondeterminism gate now judges `pl` and `pr`, and alignment became `align_with_rows`.

Re-reading the diff found two route stages, neither of which added a success line:

- functional-dependency rewriting before the canonical proof (`fd_forms`), with the gate run on the rewritten forms;
- row conditions and select-list value slots in the predicate path.

These are now obligations VP-03.O12, VP-03.O13 and VP-04.O5, with their boundaries. Because the token scan alone would miss such a stage, route-function digests were added, first pinned at `9eaa6ff` after reading those functions. `15aa16d` (#178) changed no prover source. It added `PremiseClassifier.lean`, now cited as a further partial reference for the join premises of VP-03.O6 and VP-03.O7. No level changed.

A review of the first version (scratch mutations M1 to M16) found that swapped self inputs in `prove_with_parser` and `prove_queries`, a SQLSolver entry that skipped `external_input_refusal`, `Self::`, alias and split spellings, disabled gate helpers (volatile, `output_columns`, the closed whitelist) and two ways of hiding code from the test-module filter all went unnoticed, and that a harmless reflow failed. The current version pins the public SMT entries, `prove_equivalent_sqlsolver`, `output_columns` and the volatile, input-check and closed-query files; matches success variants by bare name; and scans to the brace that closes a test module. Every digest was re-pinned at `15aa16d` in the new format, after confirming `git diff HEAD -- crates` was empty.

## Measured denominator at `15aa16d`

| Measure | Count |
| --- | --- |
| Non-test `.rs` files scanned under `crates/kumosql-prover/src` | 32 (plus `plan/tests.rs`, excluded as test-only) |
| Token occurrences, all classified | 49 (48 entries, one with count 2) |
| `Decision::Holds` uses removed before matching, count pinned | 6 |
| Public success producers (lines that set the returned success status) | 7 |
| Status mapping `SmtStatus::Proven` to `EquivalenceStatus::Proven` | 1 |
| Composition points (pass-through or aggregation) | 2 |
| Internal `StaticProof` successes | 2 |
| Paths | 9 |
| Route functions pinned by digest | 31 (28 items, 3 whole files) |
| Trust-base items outside the scan (parser, AST equality, printer, SQLX masking) | 4 |
| Helpers listed | 11 (4 pinned, 7 not) |
| Own obligations | 36 (31 absent, 5 partial, 0 exact) |
| Path Lean level | 7 absent, 2 partial (VP-03, VP-04), 0 exact |
| Exclusions | 9 |

The remaining occurrences are declarations (7), accessors (5), gates (7), backend evidence (3), consumers in other analyses (4), excluded producers (3), an excluded mapping (1), oracle evidence (1), downgrade labels (2) and unrelated search internals (4).

| Path | Success | Entry points | Lean |
| --- | --- | --- | --- |
| VP-01 | Masked SQLX queries identical after masking | `prove_equivalent`, `prove_statements` | absent |
| VP-02 | Closed queries evaluated exactly | `prove_equivalent`, `prove_statements`, `smt::prove_equivalent_smt`, `smt::prove_equivalent_smt_extended`, `smt::prove_queries`, `prove_equivalent_with_backend` (Auto, Algebraic) | absent |
| VP-03 | Canonical forms match, after an optional functional-dependency rewrite (pass 1, or pass 2 with constant propagation) | same as VP-02 | partial |
| VP-04 | Canonical forms match up to filters the predicate solver proves equal | same as VP-02 | partial |
| VP-05 | CREATE TABLE AS, CREATE VIEW or INSERT ... SELECT with equal headers (composition) | `prove_statements` | absent |
| VP-06 | Identical statements that are not queries the prover reads | `prove_statements` | absent |
| VP-07 | Scripts proven statement by statement (composition) | `prove_statements` | absent |
| VP-08 | SQLSolver answers EQ (external, opt-in) | `prove_equivalent_sqlsolver` (fixes `Backend::Sqlsolver`), `prove_equivalent_with_backend` | absent |
| VP-09 | Z3 proves a narrow fragment (external, opt-in) | `prove_equivalent_z3`, `prove_equivalent_with_backend` (Z3) | absent |

The partial correspondences are all model lemmas for single obligations:

- the join rules of VP-03: foreign-key LEFT to INNER, join removal, null-rejecting WHERE, and semi and anti joins;
- the three-valued filter reasoning of VP-04.

No Rust decision on a production path is bound to a Lean premise. The one replayed binding, Replay.lean `check_sound` for the two #171 certificate fixtures, belongs to `certificate::replay`. That module documents itself as not a production verdict, so it is listed as exclusion EX-CERTIFICATE. The Lean modules with no production verdict counterpart (Fanout, Count, KeyTransfer, BagUnion; FilterPush as an unasserted candidate) are listed under `lean.results_without_production_path`.

## High-risk boundaries found by inspection (not run)

- **VP-06**: the path that accepts identical non-query statements runs no nondeterminism gate. It also records no assumption, not even the masked-SQLX assumption that VP-01 records. So two identical volatile statements, such as `UPDATE t SET x = RAND()`, would be proven, while two identical volatile queries are refused.
- **VP-05**: CREATE TABLE AS and INSERT inherit the inner query proof. That proof does not compare output types (audit X-06), and compares names only under the default `compare_names`.
- **VP-07**: every statement in a script is proved against the same declared facts. A statement can change a table and invalidate a fact a later statement's proof uses.
- **VP-03 and VP-04** carry the audit's open findings. These are table identity (F-02, open PR #172), the unguarded DISTINCT key class (F-01), root `ORDER BY ... LIMIT` ties (F-05) and unconditional pipeline facts (F-03, F-08). #89's admission policy for those facts was not re-audited here.
- **VP-03, since #127**: when a functional-dependency rewrite applies, the nondeterminism gate judges the rewritten forms. Only the fallback (oracle, SQLSolver) re-checks the originals. The FD premises and the row conditions of VP-04 are declared facts about data the prover never reads.

These are leads for review, not confirmed defects.

## Trust base and helpers

The scan covers `crates/kumosql-prover/src` only. Every path also trusts `kumosql-sql`, which is not scanned or digested (`trust_base`):

- **TB-PARSER**: the parser keeps each query's meaning. All nine paths start from its ASTs.
- **TB-AST-EQ**: the AST's derived `PartialEq` is equality of meaning. VP-01 and VP-06 succeed on `l == r` alone, and `align_impl` requires it.
- **TB-PRINTER**: `query_to_sql_compact` prints distinct ASTs as distinct text (VP-03 canonical text, VP-04 slot-masked text).
- **TB-SQLX-MASK**: SQLX masking and section splitting are faithful. VP-01.O1 states only the reflexivity consequence.

Their anchors pin the call sites in the prover, nothing more. `helpers` lists the gate and rule helpers the paths rely on. Four are pinned by a route function: `volatile.rs`, `input_checks.rs` and `closed.rs` as whole files, and `canonical::output_columns`. Seven are not: `tie_determinism`, `eval`, the canonical rules, `fd_rewrite` and `fd`, `row_conditions`, `logic` and `schema`. For those, only verdict tokens, anchored lines and the call-site anchor are checked. Pinning them would force a re-read on every rule edit. The gap is recorded instead.

## Token rules and test scope

- `T-SUCCESS` matches a success variant by bare name (`Proven`, `Proved`, `ProvenConditionally`, `Equivalent`, `Contained`, `Holds`, `Unsat`), so `Self::Proven`, an alias, a variant import and a split over lines are all seen. `T-ALIAS` flags a new type alias, `as` rename or variant import of a Status, Verdict, Decision or Outcome type. `T-WEAK` and `T-WEAK-VARIANT` catch `Equal` and `Same` only under a verdict-like type or inside an enum.
- `logic::Decision::Holds` is a predicate-level answer, not a verdict. It is removed before matching, and its count (6) is pinned (`XS-DECISION-HOLDS`). A new use fails the check and must be reviewed.
- An inline `#[cfg(test)]` module is skipped from its attribute to its matching brace, counted with comments and literals removed. Code after it is scanned at any indentation. Code after that brace on the same line refuses to run. A file is out of scope only if every `mod` declaration that reaches it, `#[path]` included, is `#[cfg(test)]`. The set of such files is pinned (`plan/tests.rs`). `include!` refuses to run.

## What the drift check does and does not detect

Explicit module paths must resolve to a file in the scanned Rust source list.
External modules, missing targets and other extensions stop the check rather
than silently hiding verdicts.

Detected, each pinned by a control:

- a new route stage that adds no success line, such as a changed input to the static proof, or a success that flows through a variable inside a route function;
- swapped self inputs in `prove_with_parser` (behind `prove_equivalent_smt` and `_extended`) and in `prove_queries`;
- `prove_equivalent_sqlsolver` calling `run_sqlsolver` directly, bypassing `external_input_refusal`;
- a changed string literal in a route function;
- a disabled volatile gate, a disabled `output_columns` check and a widened closed-query whitelist;
- a new success line, with distinct text or as a second copy of a classified line, spelled qualified, `Self::`, through a type alias, a `use ... as`, a variant import, bare, or split over lines;
- a new `Decision::Holds`;
- `ProvenConditionally` mapped to `Proven`;
- a new success enum in a new module;
- a reworded `StaticProof` success;
- a removed producer;
- a broken source or trust-base anchor, a renamed Lean result or a removed audit row;
- code after a test module, a producer hidden by an early indented close of a test module (reported, or refused when indentation no longer balances), a test-only file also compiled through `#[path]`, and a new test-only file;
- `include!`, which refuses to run;
- a path labelled `exact` from one lemma, or `exact` without a binding;
- a producer that belongs to no path.

The reviewer's reflow of one route line over two lines (M10) now passes, as does a comment or blank-line change.

Not detected, by design or by limit:

- a change inside an unpinned helper, such as a canonicalization rule, the predicate solver, `fd_rewrite`, `row_conditions`, `tie_determinism`, `eval` or `schema` (`test_known_blind_spot_canonical_rule_change` pins this);
- any change in `kumosql-sql` (see the trust base);
- a value carried into a success by a variable, constant or function outside the route functions;
- a success variant under a new name outside the token vocabulary, or one built by a macro.

False positives and layout limits: a reflow that adds or removes a trailing comma (as rustfmt does when it splits an argument list) changes a digest. Whitespace inside string literals is collapsed before hashing, so a change only to that whitespace is missed. Enclosing items come from rustfmt-style indentation. Unbalanced indentation refuses to run rather than guess.

Rules are tracked as obligations linked to the audit, not by digest. A pass means that the inventory still matches the source text. It does not mean any obligation holds, and it does not establish Lean coverage.

## Maintenance

When the check fails, read each problem:

- **UNCLASSIFIED**: a new or changed line. Classify it and add it to a path or an exclusion.
- **STALE**: the line moved, changed or was removed.
- **expected N, found M**: a duplicated line.
- **ROUTE CHANGED**: re-read the listed paths, update the obligations if needed, then pin the new digest (`--dump-routes` prints it).
- **EXCLUDED SPELLING**: a new or removed `Decision::Holds`. Confirm it stays below the verdict level, then update `expected_count`.
- **TEST SCOPE changed**: a file became, or stopped being, test-only. Confirm the declarations and update `scan.test_only_files`.
- **anchor**, **Lean** or **audit** problems: the cited text, theorem or row changed.

Update `baseline.commit` whenever the inventory is re-read. The check is a local research tool. It is deliberately not wired into CI.
