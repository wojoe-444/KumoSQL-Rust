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
per-table row domain.

## What a search may say

`Space::find_difference(left, right, assumed_premises)` returns a `Finding`:

| Finding | Meaning |
|---|---|
| `Difference` | Both queries ran on one database and the result bags differ. A checked counterexample. |
| `AgreementWithinBounds` | Every database of the finite space agreed. **Evidence, never a proof.** |
| `BoundsReached { CaseLimit \| TimeLimit }` | A bound stopped the search first; nothing differed so far. |
| `Unsupported` | The evaluator refused a query or premise (COLLATE, window functions, `LIMIT`, a missing function). Nothing was learned. |
| `Failed` | A query raised a run-time error on a generated database (a defect of the case). |

There is deliberately no "proved" variant. A rule that is wrong from three rows on still reports
`AgreementWithinBounds` at `max_rows_per_table: 2` (see `agreement_on_every_small_database_is_not_a_proof`).
Pass `Finding::coverage()` numbers to your report; do not turn them into a verdict.

Premises are executable: `Premise::new(id, description, violation_sql)` where `violation_sql` returns
zero rows exactly when the premise holds (the same convention as #83). Assumed premises filter the
space; skipped databases are counted in `Coverage::skipped_by_premises`.

## Shrinking

`Space::shrink(left, right, &database, &Preserve { holds, violates }, &ShrinkBounds)` removes rows
and replaces cells by earlier pool values while the queries still differ, every `holds` premise stays
true and every `violates` premise stays false (the premise the witness is meant to drop). The result
is `one_minimal` unless a bound stopped it.

## Replay and #93 compatibility

`Replay::capture(space, left, right, &database, &premises, note)` re-executes everything and records:

* `to_witness_json()`: exactly `{ "tables": { table: [ {column: value, ..}, .. ] }, "left_bag": [[..], ..], "right_bag": [[..], ..] }`,
  the witness shape of the #93 fixtures. Bags are sorted for stable output; order is irrelevant.
* `to_replay_json()`: that witness under `witness`, plus `format`, `claim`, both queries, `schema`,
  `setup_sql` (`CREATE TEMP TABLE` and `INSERT` statements) and the state of each premise.
* `Replay::from_replay_json` and `verify()` re-run a stored record and fail when a bag, a premise state
  or the claim has changed.

Value encoding follows `Value::to_json`: NULL, booleans, integers and floats are JSON-native; NUMERIC and
DATE are strings.

## Limits

* The evaluator models a BigQuery subset with bytewise string comparison and no collation, no windows,
  no `LIMIT`, no arrays/structs. Cases that need them are `Unsupported`, never agreement.
* Pools are finite and small. A difference that needs a value outside every pool, more rows than the
  bound or a different semantics is outside the search.
