# Row conditions in proofs

A **row condition** says that in every row of a table where a *scope* is `TRUE`, a *predicate* is `TRUE` (or, for a `CHECK`-style condition, not `FALSE`). Ranges (`amount >= 0`), enums (`status IN ('open', 'paid')`), cross-column inequalities (`start_date <= end_date`) and guarded nullability (`status = 'paid'` implies `paid_at IS NOT NULL`) are all row conditions.

The equivalence prover (`kumosql-prover`) reads them from `TableSchema::row_conditions`. `kumosql-contracts` writes an admitted `row_predicate` fact there (see [contracts.md](contracts.md)); a Rust caller can build one with `RowCondition::new`. Nothing here reads a file, clock or network.

```rust
use kumosql::prover::{ProverSchema, RowCondition, TableSchema, prove_equivalent_smt, SmtOptions};

let mut orders = TableSchema::new(["id", "status", "paid_at"]);
orders.row_conditions.push(RowCondition::new(
    "paid_has_paid_at",
    Some("status = 'paid'"),
    "paid_at IS NOT NULL",
)?);
let schema = ProverSchema::new().with_table("orders", orders);
let result = prove_equivalent_smt(
    "SELECT id FROM orders WHERE status = 'paid' AND paid_at IS NOT NULL",
    "SELECT id FROM orders WHERE status = 'paid'",
    &SmtOptions { schema: Some(&schema), ..SmtOptions::default() },
);
// result.status == Proven; result.assumptions lists "row condition `paid_has_paid_at` on orders: ..."
# Ok::<(), Box<dyn std::error::Error>>(())
```

## What the prover does with them

| Rewrite | Example |
| --- | --- |
| Filter absorption | `WHERE status = 'paid' AND paid_at IS NOT NULL` keeps what `WHERE status = 'paid'` keeps |
| Unreachable `CASE`/`IF` arms | an enum condition removes the `'void'` arm |
| `COALESCE` collapse, conditional NOT NULL | in the `status = 'paid'` arm (or under `WHERE status = 'paid'`), `COALESCE(paid_at, 0)` is `paid_at` |
| `SAFE_DIVIDE` | read as `a / b` only when the next section holds |

A filter slot (`WHERE`, `ON`, `HAVING`, `QUALIFY`) is proven to keep the same rows. A select-list expression that differs is proven to be the same **value** in every row that reaches it: both `NULL`, or both non-`NULL` and equal, with the query's own `WHERE` clause as a (non-assumed) premise. Only per-row expressions are compared: not under `GROUP BY` or `HAVING`, and not an expression with an aggregate, window call or subquery.

## Exactness rules

String enum proofs recognize distinct nonempty words made of lowercase ASCII letters. Those labels stay distinct under binary and case-insensitive equality. The prover infers no ordering from the labels and leaves mixed-case or computed lists subject to the usual comparison checks.

* **TRUE versus UNKNOWN.** The default reading is that the predicate is `TRUE`, which also implies it is not `NULL`. A condition from a SQL `CHECK` or a Dataform `rowConditions` assertion passes `UNKNOWN`: declare it `unknown_permitted` and the prover learns only "not `FALSE`". `RowCondition::check_sql(table)` returns the zero-row query that matches the reading (`IS NOT TRUE` or `IS FALSE`), so the declaration can be checked against the warehouse.
* **Scope.** A condition is the implication `scope => predicate` over one row. It is used for the rows a proof can show are in scope, never as an unconditional fact: a condition about `status = 'paid'` says nothing about an open order or about a row whose status is unconstrained, and nothing about another table.
* **Outer joins.** A table an outer join may null-extend can show a row with every column `NULL`, which satisfies no condition. For such an alias the condition is read only where a column the table declares `NOT NULL` is not `NULL`. With no such column the condition is not applied and the proof's `diagnostics` say why.
* **Errors.** A proof that uses these conditions only compares expressions that cannot raise: columns, literals, comparisons, `AND`/`OR`/`NOT`, `IS` tests, `IN` lists, `BETWEEN`, `CASE`, `IF`, `COALESCE`, `IFNULL`. Arithmetic (it can overflow), casts and other calls are outside, so dropping or reordering a part of an expression cannot hide an error. A `/` written in a query is allowed only when it is read as below.
* **`SAFE_DIVIDE`.** `SAFE_DIVIDE(a, b)` and `a / b` are read as one only when both operands are `INT64` columns (declared type) or integer literals, so the result is a `FLOAT64` that can neither overflow nor fail, **and** `b = 0` is never `TRUE` under the conditions (a `NULL` operand gives `NULL` both ways). A nonzero denominator alone is not enough: `NUMERIC` and `FLOAT64` operands can overflow, and an operand that is an expression is not read. A user-written `/` that does not meet this makes the pair unreadable.
* **Result types.** Removing an arm must not change the type a query returns (`CASE WHEN dead THEN 2.5 ELSE 1 END` is `FLOAT64`, `1` is `INT64`). Value pairs are compared only when the types their result positions can take are the same sets.
* **Volatility.** Nothing outside the fragment is read, and the prover refuses nondeterministic queries before it gets here.
* **Contradictory conditions** that no row can satisfy together make every claim hold vacuously on an empty table; a proof that needs them is not offered. Admission in `kumosql-facts` also refuses such contracts.
* **Counterexample search.** A generated database that breaks a declared condition is not a counterexample; the search replays each condition's `check_sql` on every candidate. Conditions make random candidates harder to find, so a `NotEquivalent` answer needs a database that meets them.

## Exact premises

A proof's `assumptions` list the row conditions it used, each as ``row condition `label` on table: every row where <scope> has (<predicate>) is TRUE (declared)``. The list is minimal: after a proof is found, each condition is dropped in turn and kept only if the proof then fails. A condition left out only weakens the proof, never makes it wrong; at most 16 relevant conditions are read per question.

## Unsupported

* Conditions over several tables, aggregates, subqueries, `LIKE`, casts, `CURRENT_*` and other functions, and arithmetic inside a condition's *proven* expressions (a condition may use `+ - *`, but expressions that use arithmetic are never value-compared).
* Select-list expressions inside `GROUP BY`, `HAVING`, window or aggregate calls, and expressions inside aggregate arguments.
* A condition on a derived table, CTE or subquery alias; only base tables of the schema carry them.
* `containment` and difference-surface proofs do not read row conditions.
* Value types beyond `NULL`, `BOOL`, `INT64` and `STRING` in `kumosql-facts` row predicates.
