# Tiny-database generation and shrinking

Standalone test support for rule authors (issue #98, epic #90). It enumerates finite, tiny databases,
compares two queries on each with the in-repo evaluator (`kumosql_prover::eval`), shrinks a
difference and exports it as a replayable fixture. No warehouse, network, new crate or production
code is involved; diagnostics print tiny synthetic rows only.

| File | What it is |
|---|---|
| `tests/tiny_databases/mod.rs` | The support module (`Space`, `Finding`, shrinking, `Replay`). |
| `tests/tiny_database_rules.rs` | Focused tests and the worked examples below. |

```sh
cargo test -p kumosql-prover --test tiny_database_rules -j 2
```

Reuse it from another test target with

```rust
#[path = "tiny_databases/mod.rs"]
mod tiny_databases;
```

## Declaring a space

```rust
let space = Space::new(
    vec![
        TableShape::new("orders", vec![Column::key("order_id"), Column::int("amount")]),
        TableShape::new("promotions", vec![Column::key("promo_id"), Column::key("order_id")]),
    ],
    Bounds { max_rows_per_table: 2, ..Bounds::default() },
)?;
```

Each column has a finite **pool**. Earlier pool values are simpler (the shrinker prefers them):

| Constructor | Pool |
|---|---|
| `Column::key` | `1, 2, NULL`. Tables share it, so keys match or stay unmatched; two key columns make composite keys with a NULL part. |
| `Column::int` | `1, 2, NULL` |
| `Column::text` | `a`, `A`, `"a "`, `NULL`: case and trailing-space variants |
| `Column::float` | `0.1, 0.2, 0.3, NULL` |
| `.with_pool(..)`, `.not_null()` | Replace the pool; drop `NULL`. |

`Space::databases` and `find_difference` walk, in order: **seed** databases (`ties`, `collation`,
`precision`), then every bag of up to `max_rows_per_table` rows per table, smallest total first. Bags
are multisets, so the empty database and identical duplicate rows are always included. `Space::size`
gives the exact count. `Bounds` caps rows, examined databases (`max_cases`), wall-clock time and the
per-table row domain. `Space::new` also rejects duplicate tables or columns, names that are not plain
lower-case identifiers (they end up in fixture SQL) and pool values of the wrong type.

## What a search may say

`Space::find_difference(left, right, assumed_premises)` returns a `Finding`:

| Finding | Meaning |
|---|---|
| `Difference` | Both queries ran on one database and the result **rows** differ (exact typed values, multiplicities). A checked counterexample for the evaluator, not for BigQuery. Carries its `coverage` and the premises it assumed. |
| `ShapeOnlyDifference` | The rows agree but the column names or the value types differ (`DifferenceKind::ColumnNames`, `ValueTypes`). Not a row counterexample and not agreement. |
| `AgreementWithinBounds` | Every database of the finite space was compared and agreed. **Evidence, never a proof.** The only variant `is_agreement()` accepts. |
| `NoComparisons` | Not one database was compared (all skipped by premises). Never agreement. |
| `BoundsReached { CaseLimit \| TimeLimit }` | A bound stopped the search first; nothing differed so far. |
| `Unsupported` | The evaluator refused a query or premise (COLLATE, window functions, `LIMIT`, a missing function), or a result column mixed value types on some database. Nothing (or not everything) was learned. |
| `Failed` | A query or premise raised a run-time error on some generated databases and nothing differed on the others. |

A run-time failure is handled **per database**: it is counted (`Coverage::runtime_errors`, with
`one_sided_errors` when only one query failed, and `first_error` with its ordinal and origin) and the
search continues, so an overflow on a `precision` seed cannot hide a witness found later
(`a_precision_seed_overflow_is_counted_and_does_not_hide_a_later_witness`). If no row difference turns up
but databases failed, the finding is `Failed`, never agreement.

`Coverage` always adds up: `examined = compared + skipped_by_premises + runtime_errors +
unsupported_databases`. Report all of it; do not turn it into a verdict.

There is deliberately no "proved" variant. A rule that is wrong from three rows on still reports
`AgreementWithinBounds` at `max_rows_per_table: 2` (see `agreement_on_every_small_database_is_not_a_proof`).

Premises are executable: `Premise::new(id, description, violation_sql)` where `violation_sql` returns
zero rows exactly when the premise holds (the same convention as #83). Assumed premises filter the
space; skipped databases are counted in `Coverage::skipped_by_premises`. A premise that fails at run
time on a database makes that database undecidable: it is counted as a run-time error, not compared.

## Exact comparison

Rows are compared by **type and exact value**: an INT64 `1` is not a FLOAT64 `1.0`, floats compare by
bit pattern (`-0.0` is `0.0`, NaN is NaN), `0.1 + 0.2` is not `0.3`, NUMERIC ignores trailing zeros, and
duplicates count (multiplicity). There is no `group_key` rounding. Column names must match too. Before
rows are called different, the numeric columns of the two sides are widened to the widest type present
(INT64 < NUMERIC < FLOAT64); if that makes them equal the finding is shape-only.

What the evaluator cannot provide, and what that means:

* **No typed `NULL` and no result schema.** A `NULL` carries no type, so an INT64 `NULL` and a STRING
  `NULL` are the same here, and agreement says nothing about the result schema (see
  `documented_limit_a_typed_null_and_the_schema_are_not_available`).
* **Mixed `IF`/`CASE`/`COALESCE` coercion is not modelled.** `IF(c, 1, 1.5)` returns INT64 `1` or FLOAT64
  `1.5` as the branch dictates, where BigQuery types the column FLOAT64. A result column that holds
  more than one value type on one side makes that database `unsupported_databases`, never compared.
* **No claim of BigQuery fidelity.** A `Difference` shows that the in-repo evaluator separates the two
  queries; confirm it on the warehouse before relying on it.

## Shrinking

`Space::shrink(left, right, &database, &assumed, &Preserve { holds, violates }, &ShrinkBounds)` removes
rows and replaces cells by earlier pool values while the queries still differ in their rows, every
`assumed` and `holds` premise stays true and every `violates` premise stays false (the premise the
witness is meant to drop). The `assumed` premises are the ones the search ran under; pass
`Difference::assumed`, or call `Space::shrink_difference(left, right, &difference, ...)` which does.
Without that guard a cell simplification can break an assumed premise
(`shrinking_keeps_the_premises_the_search_assumed`). A premise required both to hold and to be violated
is `ShrinkError::Contradictory`.

The start must be a database of the space (`Space::validate_database`): exactly its tables and
columns, rows of the right width, every cell a pool value (or a seed value). Anything else is
`ShrinkError::Malformed` with a message naming tables, columns and row numbers, never values. A start
without the property is `NotReproducible`. The result is `one_minimal` unless a bound stopped it.

## Replay and #93 compatibility

`Replay::capture(space, left, right, &database, &premises, note)` validates the database, re-executes
everything and records:

* `to_witness_json()`: exactly `{ "tables": { table: [ {column: value, ..}, .. ] }, "left_bag": [[..], ..], "right_bag": [[..], ..] }`,
  the witness shape of the #93 fixtures. Bags are sorted for stable output; order is irrelevant. The witness
  alone cannot tell a row difference from a shape-only one (equal bags): read `claim`.
* `to_replay_json()`: that witness under `witness`, plus `format`, `claim` (`checked_difference`,
  `shape_only_column_names`, `shape_only_value_types` or `no_difference_on_this_database`), both queries,
  `left_columns`/`right_columns`, `schema`, `setup_sql` (`CREATE TEMP TABLE` and `INSERT` statements) and
  the state of each premise.
* `Replay::from_replay_json` parses a stored record **strictly**: unknown or missing keys at any level,
  witness tables other than the schema's, rows with missing or extra columns, ill-typed cells,
  non-canonical types, identifiers that are not `[a-z_][a-z0-9_]*`, bag rows of the wrong width,
  repeated premise ids and a `setup_sql` that is not the setup of the schema and witness tables are all
  errors, never panics. Row, bag and table order do not matter (records are canonicalised) but
  multiplicities do.
* `verify()` re-runs the record and fails when a bag, a column list, a premise state or the claim has
  changed.

Value encoding follows `Value::to_json`: NULL, booleans, integers and finite floats are JSON-native
(integers stay exact beyond 2^53); NUMERIC and DATE are strings.

## Limits

* The evaluator models a BigQuery subset with bytewise string comparison and no collation, no windows,
  no `LIMIT`, no arrays/structs. Cases that need them are `Unsupported`, never agreement.
* No typed `NULL`, no result schema and no mixed-type coercion (see "Exact comparison"); results are
  the evaluator's, not BigQuery's.
* Pools are finite and small. A difference that needs a value outside every pool, more rows than the
  bound or a different semantics is outside the search.
* `setup_sql` is checked textually against the witness; the evaluator cannot execute it, so replay runs
  the witness tables, not the script.
* This support runs on the prover crate's own evaluator. To challenge successful proofs with an
  evaluator that shares no code with the prover beyond the parser and core types (`kumosql-eval`),
  typed result schemas, NaN, infinities and INT64 bounds, see the proof challenge
  (`crates/kumosql/tests/proof_challenge`, [docs/proof-challenge.md](../../../../docs/proof-challenge.md)).
