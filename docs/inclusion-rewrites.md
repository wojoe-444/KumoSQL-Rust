# Inclusion-based join rewrites

The prover's canonicalizer can use an **inclusion** (every in-scope row of a child table has a matching in-scope row in a parent table) to prove a few join rewrites. A proof rests on exact, listed premises; an inclusion alone never removes a join that can multiply rows.

```rust
use kumosql_prover::{prove_equivalent, InclusionFact, ProveOptions, ProverSchema, TableSchema};

let schema = ProverSchema::new()
    .with_table("orders", TableSchema::new(["id", "cust_id"]).with_not_null(["cust_id"]))
    .with_table("customers", TableSchema::new(["id", "active"]))
    .with_inclusion(
        InclusionFact::new("orders", ["cust_id"], "customers", ["id"]).with_parent_filter("active = TRUE"),
    );
let result = prove_equivalent(
    "SELECT o.id FROM orders o LEFT JOIN customers c ON o.cust_id = c.id AND c.active = TRUE",
    "SELECT o.id FROM orders o JOIN customers c ON o.cust_id = c.id AND c.active = TRUE",
    &ProveOptions { schema: Some(schema), ..ProveOptions::default() },
);
// Proven; result.assumptions lists the inclusion (with its scope) and the NOT NULL it used
```

Declared facts are **assumed, not checked**: `InclusionFact::violation_sql()` returns the query that has no rows exactly when a fact holds. Plain foreign keys (`TableSchema::foreign_keys`) are read as unfiltered inclusions. `kumosql-contracts` writes admitted scoped inclusions into `ProverSchema::inclusions` (see [contracts](contracts.md)).

## The fact

| Part | Meaning |
| --- | --- |
| `child`, `child_columns`, `child_filter` | the rows the fact is about; a filter is a deterministic boolean SQL expression over unqualified columns |
| `parent`, `parent_columns`, `parent_filter` | the rows the child rows are included in. Filtering the parent may destroy the fact, filtering the child keeps it |
| `matching` | `sql`: a child tuple with a `NULL` is exempt. `null_safe`: a `NULL` needs a `NULL` parent. An `=` join matches neither, so a rewrite always also needs non-`NULL` child keys |
| `multiplicity` | `set` or `bag`. Neither says the parent is unique |

## The rules

| Rewrite | Needs, besides the inclusion |
| --- | --- |
| `LEFT JOIN` to `INNER JOIN` | the `ON` equalities are exactly the fact's column pairs; every other `ON` conjunct reads only the parent and is a conjunct of the fact's parent scope; child key columns are `NOT NULL` (declared, or a rejecting top-level `WHERE` conjunct); every conjunct of the child scope is a top-level `WHERE` conjunct; the child is not null-extended by an outer join |
| drop `WHERE EXISTS (...)` / `x IN (SELECT ...)` | the same, for a single-table sub-query; `NOT EXISTS` / `NOT IN` are left alone |
| remove a bridge (spine) table `A ⋈ P ⋈ B` to `A ⋈ B` | the same, plus a declared **unique key** on the parent columns the inclusion pins, `P` read nowhere else, and conjuncts that read only `P` implied by the parent scope. Other tables' equalities with `P` become equalities with the anchor `A` (a type assumption is recorded when the column types are not declared) |

Scopes are compared **conjunct by conjunct after the canonicalizer's normalization**, never reasoned about: a different, weaker or merely related scope does not stand in for the stated one. A stronger scope than the join's residual does.

## Not supported

* `SELECT DISTINCT` / set-semantics removal of a non-unique parent, `NOT EXISTS` / anti-joins, `NULL`-safe (`IS NOT DISTINCT FROM`) joins, joins on a subset of the fact's columns, parent-scoped (rather than whole-table) unique keys, `LEFT JOIN` bridges, and inclusions whose child is a derived table or CTE.
* Scopes beyond what the fact states: no implication reasoning between filters.
* The bag multiplicity bound is recorded, but no rule uses it.
* The MCP needed-facts search lists an inclusion among assumptions; it does not yet try dropping it.

## Soundness evidence

`crates/kumosql-prover/tests/fixtures/inclusion_rewrites.json` holds adversarial cases (filtered and unfiltered parents, residual `ON` conditions, nullable and NULL-safe keys, child scope, null-extended children, duplicated spines, bag containment) in the format of the [conditional-proof corpus](../crates/kumosql-prover/tests/conditional_fixtures/README.md). `tests/inclusion_rewrites.rs` verifies each case by execution and runs the prover as a `check_rule` rule over this corpus and the shared one. The bounded counterexample search discards databases that break a declared inclusion; finding no counterexample never admits a rewrite.
