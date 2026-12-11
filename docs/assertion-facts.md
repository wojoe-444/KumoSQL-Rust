# Assertions as facts

`kumosql_analysis::assertion_facts` (`kumosql::analysis::assertion_facts`) reads the Dataform assertions of a loaded project and returns [facts](facts.md): what each assertion guarantees **when it passes**, with where it was written. It never states more than the assertion checks. What it cannot state exactly it returns as *unmined*, with a reason.

It reads only the loaded project. It runs no query, touches no file and makes no network call, and its diagnostics name kinds of constructs, never SQL text or literals.

```rust
use kumosql::analysis::assertion_facts::{mine_pipeline, UnminedCode};
use kumosql::facts::{admit, AdmissionContext, SelectionPolicy};

let pipeline = kumosql::pipeline::load_sqlx_project(std::path::Path::new("."), None)?;
let report = mine_pipeline(&pipeline);
for m in &report.mined {
    println!("{}  <- {}", m.fact, m.origin.label());
}
for u in report.unmined_with(UnminedCode::NotInNullSemantics) {
    println!("{}: {}", u.model, u.detail);
}
let (graph, evidence) = report.graph()?;
let admitted = admit(&graph, &evidence, SelectionPolicy::contractual(), &AdmissionContext::new());
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Where it lives

The adapter is in `kumosql-analysis`, not `kumosql-facts` (which stays data only, with no project loading) and not `kumosql-pipeline` (which does not know the fact model). `kumosql-analysis` already depends on both the pipeline (models, claims, spans) and the SQL parser, and adds only a dependency on `kumosql-facts`.

## API

| Item | Purpose |
| --- | --- |
| `mine_pipeline(&Pipeline) -> MiningReport` | Every model of a project |
| `mine_model(&Model, resolve) -> MiningReport` | One model: its inline claims (`Model::assertion_scope`) and, for an assertion action, its SQL |
| `mine_violation_sql(sql, resolve) -> SqlMining` | One violation query, for SQL that is not a project model |
| `MiningReport::{mined, unmined, facts(), of(id), unmined_with(code)}` | The result |
| `MiningReport::graph() -> (FactGraph, EvidenceTable)` | Each fact given in a graph, one evidence record per place it was written |
| `MinedFact { fact, id, origin: FactOrigin, status: DisabledState }` | A fact with its place (`model`, `path`, `span`, `config_key`, `shape`) |
| `Unmined { model, path, span, code: UnminedCode, detail }` | A claim or shape that was declined, and why |

Reports serialize with serde.

## What each shape means

A zero-row assertion passes when its query returns nothing. The mined fact follows from that and says no more.

| Written as | The query lists | Fact |
| --- | --- | --- |
| `nonNull: [c]` | rows with `c IS NULL` | `NOT NULL c` |
| `uniqueKey`, `uniqueKeys` | `GROUP BY` key groups of more than one row (`NULL`s equal) | unique, null-safe |
| `rowConditions: [p]` | `WHERE NOT (p)` | row predicate `p`, `UNKNOWN` permitted |
| `WHERE c IS NULL [AND f]` (also `UNION ALL` branches) | rows of scope `f` with `NULL` | `NOT NULL c`, scope `f` |
| `WHERE a IS NULL OR b IS NULL` | either `NULL` | `NOT NULL a` and `NOT NULL b` |
| `GROUP BY k HAVING COUNT(*) > 1`, also `COUNT(1)`, `>= 2`, and the `SELECT * FROM (SELECT k, COUNT(*) AS n ..) WHERE n > 1` form | duplicate groups | unique `k`, null-safe, in the `WHERE` scope |
| `WHERE v` | rows where `v` is `TRUE` | row predicate `NOT v`, `UNKNOWN` permitted |
| `child LEFT JOIN parent ON c.k = p.k [AND parent filter] WHERE p.k IS NULL [AND child filter]`, `USING (k)` | child rows with no `=` match | inclusion (SQL matching) **and** `NOT NULL` on each child key, both in the child scope |
| `FROM child WHERE NOT EXISTS (SELECT .. FROM parent WHERE p.k = c.k [AND ..])` | the same | the same facts |
| `SELECT k FROM child EXCEPT DISTINCT SELECT k FROM parent` | child tuples with no null-safe equal | inclusion, null-safe, no `NOT NULL` |
| `.. EXCEPT ALL ..` | tuples the child has more often | bag inclusion, null-safe |

Filters are kept as the **scope** of the fact (child scope and parent scope for an inclusion) and are never dropped: a check restricted by `WHERE status = 'paid'` yields a fact about paid rows only. If a filter cannot be stated exactly, nothing is mined from that shape.

### Why the `NULL` cases differ

* `GROUP BY`, `UNION` and `EXCEPT` treat `NULL`s as equal; `=`, `JOIN` and `EXISTS` do not.
* An anti-join or `NOT EXISTS` lists a child row whose key is `NULL` (nothing equals it), so passing means the key is non-null. That is why it also yields `NOT NULL`. `EXCEPT DISTINCT` does not list a `NULL` child that has a `NULL` in the parent, so it yields no `NOT NULL`.
* `rowConditions` and a violation `WHERE` list rows where the condition is `TRUE`/`FALSE` only. A `NULL` amount is not listed by `WHERE amount < 0`, so the fact permits `UNKNOWN` and does not imply non-null.
* `LEFT JOIN .. WHERE p.col IS NULL` is read only when `col` is one of the join key columns. A matched row can have any other parent column `NULL`.

## What is declined, and why

Every declined shape is returned with an `UnminedCode`:

| Code | Cases |
| --- | --- |
| `limit` | `LIMIT` or `OFFSET` anywhere. `LIMIT 0` or an offset hides violations, and a limited side of `EXCEPT` is not the table. |
| `unsupported-select` | `DISTINCT`, `AS STRUCT`/`VALUE`, `QUALIFY`, named windows, grouping inside `NOT EXISTS` or `EXCEPT` |
| `with-clause`, `pipe-syntax` | `WITH` can rename a table; pipe syntax is not read |
| `unsupported-source`, `time-travel-or-sample` | derived tables (a `DISTINCT` subquery can hide duplicates), several joins, `INNER`/`RIGHT`/`FULL` joins, `FOR SYSTEM_TIME AS OF`, sampling |
| `no-where` | no `WHERE`: lists every row |
| `unsupported-predicate` | functions, arithmetic, casts, `LIKE`, subqueries, float or date literals, nested fields. Facts compare columns and `INT64`/`STRING`/`BOOL`/`NULL` literals only. |
| `unqualified-column` | a bare column where two tables are in scope. No schema says which table owns it. |
| `non-key-join-condition` | join or correlation by anything but column equality, uncorrelated `NOT EXISTS`, a child-side condition in `ON` |
| `parent-column-not-join-key` | `p.payload IS NULL` after a `LEFT JOIN` |
| `not-in-null-semantics` | `NOT IN (subquery)`: one `NULL` in the subquery makes it return nothing for every row, so passing proves no inclusion |
| `unsupported-grouping`, `unsupported-having`, `count-of-column` | `GROUP BY` an expression, position, `ALL`, `ROLLUP`; an alias that shadows a key; `HAVING COUNT(*) > 2`; `COUNT(col)` over several columns |
| `functional-dependency-null-mix` | `HAVING COUNT(DISTINCT v) > 1` misses a group mixing `NULL` and one value, so it is not a functional dependency |
| `unsupported-set-operation`, `unsupported-projection` | `INTERSECT`, chained `EXCEPT`, `EXCEPT` without `DISTINCT`/`ALL`, `SELECT *` or expressions as `EXCEPT` columns, aggregates in the select list |
| `unresolved-claim`, `unreadable-config`, `unresolved-expression` | computed config (kept unknown by the loader), an `assertions` value that is not an object, a Dataform expression left in SQL |
| `merge-key` | an incremental table's top-level `uniqueKey` is not checked by Dataform |
| `unparsable-sql`, `not-one-query`, `invalid-claim`, `invalid-fact` | the text is not a query the parser reads, or a claim has no usable columns |

A single-column `HAVING COUNT(k) > 1` is mined as a unique fact with **SQL** matching (`COUNT(k)` ignores `NULL` keys, so `NULL`s may repeat).

A `UNION` or `UNION ALL` is empty exactly when every branch is, so branches are read one by one: one can be mined while another is declined. Other `OR` chains split the same way (no row may make any disjunct `TRUE`). A top-level `AND` is never split into a scope and a violation, except to peel off one `IS NULL` test from filters beside it.

## Disabled assertions

A model with `disabled: true`, or an assertion action with it, is still mined. The fact carries `status: Disabled`, and `MinedFact::evidence()` marks its evidence disabled, so [admission](facts.md) ignores it and a proof that only it supported is reported as lost. A computed `disabled` is `Unknown` and is treated the same, because the assertion may not run. Mining does not say whether Dataform still runs the generated assertions of a disabled table.

Evidence is *asserted* and *detective*: an assertion that has run and passed is not recorded here. Under the `strict` policy nothing mined is admitted until a caller attaches a passing observation of the exact fact. The `contractual` policy admits live assertions with the unverified claim as an assumption.

## Normalization

Standalone SQL is recognized on its syntax tree with a small set of rewrites that read only the query: parentheses are dropped, `UNION` branches are read separately, `LEFT JOIN .. IS NULL` and `NOT EXISTS` become one anti-join record, and a derived-table wrapper around a duplicate count is read through. The prover's canonicalizer is not used: it rewrites with a schema's `NOT NULL`, uniqueness and foreign keys, so mining with it would let a fact justify its own extraction, and its output is shaped for proving equivalence, not for reading which `NULL` rows a check lists. Nothing in mining depends on any fact, mined or supplied.

## Names

Relations are the project's lower-case keys (`project.dataset.table`). A table the project does not know keeps its written, lower-cased spelling. Columns are lower-cased because BigQuery matches them case-insensitively. Column collations, floating point and date comparisons are not modeled.

## Unsupported

* Windows (`COUNT(*) OVER (PARTITION BY k) > 1`, `ROW_NUMBER() > 1`), `NOT IN`, `INTERSECT`, aggregate-only checks (`HAVING COUNT(*) > 0`), several joins, and `SELECT *` on both sides of `EXCEPT`.
* Functional dependencies, including the exact form `HAVING COUNT(DISTINCT v) > 1 OR (COUNT(v) > 0 AND COUNT(v) < COUNT(*))`.
* Row conditions that call functions or compare floats or dates. They are unmined; use a custom fact to state them.
* Compiled graphs keep the generated assertion SQL, which is mined with the shapes above. Dataform's own generated `uniqueKey` and `nonNull` SQL are recognized; anything else generated is mined only if it is one of these shapes.
