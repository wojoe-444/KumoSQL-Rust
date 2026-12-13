# SQL and SQLX proofs and Rust replay

Run from a Git checkout with Lean 4.24.0 on PATH, Python 3.10 or later,
and the workspace Rust toolchain.

```sh
python3 -ISB experiments/check_lean.py
```

The [runner](../../check_lean.py) compiles every Lean file under
`experiments/` with warnings as errors. It regenerates the Darwin module
through the existing pinned experiment and isolates the two different
modules named Replay. It checks printed axiom reports against
`propext`, `Classical.choice` and `Quot.sound`, and rejects source occurrences
of `sorry`, `admit`, `axiom` and `native_decide`. These checks complement Lean's
kernel. They do not audit every dependency of every declaration or run
every experiment's separate discovery and mutation suite.

The runner writes generated Lean and compiled modules to a temporary
directory. Cargo uses its normal build directory and dependency cache,
and may fetch locked packages. The Rust integration test reads tracked
SQL and SQLX files from the checkout. The replay uses synthetic tables
in memory and emits only counts, flags, offsets and synthetic results.
No warehouse, network transport, JavaScript runtime or solver is used
for evaluation. Lean is a development dependency only.

## What the theorems establish

| Module | Result for arbitrary inputs | Rust boundary |
| --- | --- | --- |
| [Front](Front.lean) | Accepted section sequences cover the declared length exactly. A successful stabilized SQLX formatting call is idempotent. Read-only acceptance requires one classified query within budget. Changing a placeholder's multiplicity requires rewrite mode and a literal table outside a synthetic clause. | [SQLX](../../../crates/kumosql-sql/src/sqlx.rs), [formatting](../../../crates/kumosql-sql/src/formatting.rs), [validation](../../../crates/kumosql-sql/src/validation.rs). The scanner, statement classification, regex counts and formatting pass are inputs. |
| [Offsets](Offsets.lean) | For ordered edits with a positive sentinel end within each replacement, original coordinates are monotone and bounded. Unchanged gaps and the tail map exactly. Synthetic prefixes and suffixes have zero source width. | [Parser](../../../crates/kumosql-sql/src/parser/sqlx_input.rs) uses the sentinel end. The diagnostic map uses the replacement end. The model uses relative byte lengths and natural numbers. UTF-8 boundaries and construction of the edit list remain Rust obligations. |
| [Binding](Binding.lean) | Exactly one nontrivial SQL body and at most one config survive collection. Pairing requires ordered token agreement and resolved paths for every call. With unique keys, all keys are consumed exactly when every key has an eligible occurrence. Equal CTE read counts exclude capture if existing CTE reads stay local. | [SQLX evaluator](../../../crates/kumosql-eval/src/sqlx.rs) provides triviality, literal resolution, table positions and CTE classification. The model starts after the plain SQL fast path. |
| [Bags](Bags.lean) | Exact per-key multiplicities of UNION ALL, UNION DISTINCT, INTERSECT DISTINCT and EXCEPT DISTINCT. Intersection and difference partition left support. LIMIT and OFFSET respect projection after ordering. UNNEST recovers values and zero-based offsets. | [Engine](../../../crates/kumosql-eval/src/engine.rs) supplies aligned, coerced grouping keys and sorted input. Equality on keys represents grouping, including the NULL class. |
| [Aggregates](Aggregates.lean) | COUNT and COUNTIF partition rows. INT64 SUM uses all nonempty prefixes of the non-NULL values. A final overflow is a runtime error. An intermediate overflow with a representable total is unsupported. Empty and all-NULL inputs yield NULL. | [Aggregates](../../../crates/kumosql-eval/src/aggregates.rs) supplies evaluated values after any DISTINCT step. The model uses mathematical integers for accumulation. |

### Analytic windows

These proofs start with one ordered partition in
[`windows.rs`](../../../crates/kumosql-eval/src/windows.rs). They assume
validated arguments, representable row counts and correctly sorted keys.

* [Numbering](Numbering.lean) proves the bucket boundaries, sizes and
  allocation formula for NTILE. For any positive bucket count, every row
  belongs to a bucket, and only the first remainder buckets get an extra
  row. Capping a bucket count above the maximum machine word preserves
  all results when the partition size is smaller than that maximum.
  The peer group lemmas characterize RANK, DENSE_RANK and the exclusive
  peer end by counting earlier rows or groups.
* [WindowFrames](WindowFrames.lean) proves position bounds for LEAD and
  LAG, including offset zero, and relates the navigation scan to indexing
  after optional NULL removal. It proves that clamped ROWS intervals
  select exactly the in-partition indices satisfying the signed bounds.
  For INT64 and scaled NUMERIC keys, saturating an out-of-range endpoint
  preserves both strict and inclusive comparisons. Since all keys are
  strictly inside the signed 128-bit limits, the search cuts are unchanged.
* [WindowReplay](WindowReplay.lean) proves the counts for two ROWS
  frames and composes the cut results for RANGE counts. The numeric
  model quantifies over the ordered numeric slice. Classification of
  NULL, NaN and infinite keys, floating-point arithmetic, collation,
  partition construction and tie sensitivity remain outside these proofs.

Related general results cover [SQLX masking and recovery](../../lean-sqlx/),
[NULL logic, joins and certificates](../../lean-joins/),
[row-level join identities](../../lean-foundation/),
[bag observations](../bags/), [grouping and dependencies](../grouping/)
and [guarded errors](../errors/).

## What the finite replay checks

The [Rust producer](../../../crates/kumosql-eval/tests/lean_behavior.rs)
enumerates tracked `.sql` and `.sqlx` files with Git. The initial corpus
has 8 SQL and 128 SQLX files. The deliberately malformed
[broken.sqlx](../../../crates/kumosql-cli/tests/fixtures/dataform/definitions/broken.sqlx)
must fail splitting, parsing and formatting. The other files must succeed.
New fixtures enter the run automatically. A new intentionally negative
fixture needs an explicit expectation and corresponding replay count.

* For each file Lean recomputes the read-only decision from the strict
  parse classification at three character limits. It also checks byte
  partitions for every successful split.
* Rust checks exact source slices, lexer coverage on successful lexing,
  token and role counts, printer reparsing, default formatting stability,
  block preservation, sentinel freshness, unchanged mask recovery and
  diagnostic offsets at every byte. These assertions run alongside the
  Lean checks.
* Lean checks 64 set-operation results on pairs of four synthetic bags
  and 32 integer sums across plain table names, ref, resolve and self.
  The test uses zero as a NULL marker and uses nonzero integers for
  present values. The empty, duplicated and overflow cases are deliberate.
* The [window replay](../../../crates/kumosql-eval/tests/lean_behavior/windows.rs)
  runs the same nine offsets on plain SQL and SQLX with a literal ref.
  Each checks LEAD, LAG, two ROWS counts and NTILE. Two more observations
  compare ascending and descending NUMERIC RANGE counts with exact
  arithmetic, including duplicates and endpoints outside signed 128 bits.
* Four cases from the pinned [GoogleSQL rank sample](../../../crates/kumosql-googlesql-fixtures/fixtures/sample/analytic_rank.test)
  use the printed preparation tables and expected bags. Rust checks entire
  rows for `rank_bool`, `rank_int64`, `rank_str_int64` and `rank_bytes`.
  It encodes ordered peer groups as consecutive integers per partition.
  Lean independently computes ranks for all six resulting partitions.
  This covers these four queries only. No external checkout is required.

A green run establishes the stated model results and concrete observations.
It does not establish that arbitrary Rust executions refine those models.
In particular, SQL embedded in Rust strings, JSON or other assets is outside
the file inventory. General lexer and grammar correctness, full AST and
printer equivalence, scripts, JavaScript data extraction, types, all scalar
functions, remaining window behavior, lineage, rewrite rules and prover verdicts
still need separate proofs and implementation correspondence.
