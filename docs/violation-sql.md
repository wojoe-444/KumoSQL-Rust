# Violation SQL and Dataform assertions

`kumosql-checks` (`kumosql::checks`) turns a [fact](facts.md) into a BigQuery query that returns **zero rows exactly when the fact holds**, a standalone check script, or a Dataform assertion file. It renders text. It never runs a query, opens a connection, reads a file, loads a project or writes one, and it depends only on `kumosql-facts`, so generation works without Dataform or a warehouse. What to do with the text, including running it, is the caller's decision. Nothing is adopted, registered or enforced for you.

```text
cargo run -p kumosql-checks --example orders_checks
```

On the command line, `kumosql checks --contracts FILE` writes the query and the assertion of each contract, and `kumosql contracts-check` runs the queries on local rows.

```rust
use kumosql::checks::{dataform_assertion, violation_sql, CheckOptions, TableRef};
use kumosql::facts::Fact;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let fact = Fact::unique("orders").columns(["order_id"]).build()?;
    let options = CheckOptions::new()
        .bind("orders", TableRef::table("my-project.sales.orders"));
    let script = violation_sql(&fact, &options)?.standalone();
    assert!(script.trim_end().ends_with(';'));

    let options = CheckOptions::new().bind("orders", TableRef::dataform("stg_orders"));
    let file = dataform_assertion(&fact, &options)?;
    assert!(file.file_name.ends_with(".sqlx"));
    Ok(())
}
```

| Function | Returns |
| --- | --- |
| `violation_sql(&Fact, &CheckOptions)` | `ViolationSql { fact, kind, description, sql, columns }`; `.standalone()` adds a comment header and a semicolon |
| `dataform_assertion(&Fact, &CheckOptions)` | `DataformAssertion { fact, name, file_name, source, dependencies }`: a `config { type: "assertion" }` block and the query |

Both return `Result<_, CheckError>`. Output is derived from the **normalized** fact, so facts with equal `FactId`s give identical text, and a `Dataform` file name is `kumosql_<kind>_<first 16 hex of the id>.sqlx` unless `CheckOptions::assertion_name` says otherwise.

## What each query returns

A row is a violating group (or, for row-level facts with identity columns, a violating row). Columns are the key columns under their own names, then `violating_rows`, the number of in-scope rows in the group. Rows carry only what the fact itself names; values reach you only through your own warehouse, and `CheckOptions::identity(relation, columns)` is the opt-in to return row identifiers.

| Fact | Query | Semantics preserved |
| --- | --- | --- |
| Unique | `GROUP BY key HAVING COUNT(*) > 1` over the scope | Null-safe: `GROUP BY` puts `NULL`s in one group. SQL matching adds `key IS NOT NULL` for every key column first (SQL `UNIQUE`) |
| Functional dependency | `GROUP BY determinant HAVING COUNT(DISTINCT d) > 1 OR (COUNT(d) > 0 AND COUNT(d) < COUNT(*))`, `OR`ed over dependents | A group mixing `NULL` and a value violates, the case `COUNT(DISTINCT d) > 1` misses. Duplicate identical rows are fine. SQL determinant matching skips `NULL` determinants. An empty determinant checks the whole scope as one group |
| Not null | `WHERE scope AND col IS NULL` | Grouped count, or identity columns |
| Row predicate | `WHERE scope AND NOT COALESCE(pred, FALSE)`; with `.unknown_permitted()`, `WHERE scope AND NOT (pred)` | Kleene logic. `UNKNOWN` violates by default and is allowed when permitted (Dataform `rowConditions`, SQL `CHECK`) |
| Set inclusion | child tuples in the child scope with `NOT EXISTS` a parent tuple in the **parent scope** | Filter on each side applies on that side only. SQL matching: a child tuple with a `NULL` is exempt and a `NULL` parent matches nothing (`=`). Null-safe: `IS NOT DISTINCT FROM` |
| Bag inclusion | per-tuple counts of each side joined; reports missing parents and `c.n > p.n` | `violation` column says `missing_parent` or `excess_multiplicity`; same matching and scope rules |

Scopes become `WHERE` terms, so a row whose filter is `FALSE` or `UNKNOWN` is out of scope. The parent filter of an inclusion sits inside the `NOT EXISTS`; filtering the child cannot create a violation, filtering the parent can. Mutual inclusion is two facts and never implies uniqueness.

## Dataform

`dataform_assertion` writes the same query with relations as `${ref("name")}` (or `${ref("schema", "name")}`), which also declares the dependency (`DataformAssertion::dependencies`). A relation not bound with `TableRef` is written as `${ref("<relation name>")}`, which is only valid when the relation name is a plain action name (`A-Za-z0-9_-`). Bind a literal path with `TableRef::table` to avoid a reference. A Dataform assertion passes when its query returns no rows. Bind `TableRef::dataform` only for assertion output; plain SQL refuses it with a reason.

Identifiers and string literals are rendered with BigQuery escapes. Plain SQL output escapes backtick, backslash, quotes and control characters, so a name or value cannot end a quoted token or the comment header. SQLX text goes through a JavaScript template, so Dataform output **refuses** any identifier or literal that contains `${` or needs a backslash escape (`Unsupported::SqlxText`). The plain SQL form of the same fact is still available. The Dataform file layout was written from Dataform's documented conventions and is not compiled by this repository's tests; compile it in a project before relying on it.

## Unsupported cases

Each is a returned reason, never an approximation:

- `Fact::Custom`: no defined SQL meaning (`Unsupported::CustomFact`). Disjointness, cardinality bounds, aggregate conservation and similar facts are custom facts today. For join match counts and disjoint keys, use the separate [relational checks](relational-checks.md).
- A fact that fails `Fact::validate` (`CheckError::InvalidFact`).
- Dataform output for relation names that are not valid `ref` names, for `${` or backslash-escaped text, and for an assertion name that is not `[A-Za-z_][A-Za-z0-9_]*`.
- A relation bound to `TableRef::dataform` in plain SQL.

Limits to know:

- **Types.** The fact model covers `NULL`, `BOOL`, `INT64` and `STRING`. A key or dependent column of a type BigQuery cannot group or count distinct (`ARRAY`, `STRUCT`, `GEOGRAPHY`, `JSON`) fails when the query runs, not here. Comparing literals of a type BigQuery will not compare with the column is a BigQuery compile error, the SQL analogue of the facts crate's evaluation error.
- **Collation.** The reference semantics compare strings by code point. A column with a non-default collation compares by that collation in the generated SQL.
- **Cost.** The checks scan the tables they name. Null-safe inclusion uses `IS NOT DISTINCT FROM`, which BigQuery may not execute as a hash join; prefer SQL matching on non-null keys when that is true of the data.
- **Equivalence of statement forms.** A passing check is evidence about the current data only. It is not a proof that the fact holds tomorrow, and a failing one lists violating groups, not a repair.

## How it is verified

`cargo test -p kumosql-checks` runs, with the in-repo evaluator (`kumosql_prover::eval`) and no warehouse:

- an exhaustive differential test: for each fact shape (matching modes, scopes, composites, repeated columns, bag containment, `UNKNOWN` policy), **every** small instance over `{NULL, 1, 2}` is checked, and the rows the SQL returns (keys and counts) must equal what `Fact::check` implies;
- the conditional-proof fixture corpus (issue #55): each fixture premise expressible as a fact gets its generated SQL run on every fixture instance, empty exactly on the instances that satisfy it, and returning the same violating keys as the fixture's own hand-written query where both return key columns. Premises of kind disjointness and cardinality are asserted unsupported;
- exact-text, quoting and escaping, injection, identifier collision, stability and refusal tests.

## Recover a fact from a generated assertion

This example works with `kumosql = "=0.4.4"`. The declaration resolves to
`project.sales.orders` under the workflow settings. Use that full name for
both the fact and its binding so the miner recovers the same fact ID.

```rust
use std::collections::BTreeMap;
use kumosql::analysis::assertion_facts::mine_pipeline;
use kumosql::checks::{dataform_assertion, CheckOptions, TableRef};
use kumosql::facts::Fact;
use kumosql::pipeline::load_from_files;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let table = "project.sales.orders";
    let key = Fact::unique(table).columns(["order_id"]).build()?;
    let options = CheckOptions::new().bind(table, TableRef::dataform_in("sales", "orders"));
    let file = dataform_assertion(&key, &options)?;
    let files = BTreeMap::from([
        ("workflow_settings.yaml".into(), "defaultProject: project\ndefaultDataset: sales\n".into()),
        ("definitions/orders.sqlx".into(),
         r#"config { type: "declaration", schema: "sales", name: "orders" }"#.into()),
        (format!("definitions/assertions/{}", file.file_name), file.source),
    ]);
    let pipeline = load_from_files(&files, None)?;
    let report = mine_pipeline(&pipeline);
    for skipped in &report.unmined {
        eprintln!("{}: {:?} ({})", skipped.model, skipped.code, skipped.detail);
    }
    assert!(report.mined.iter().any(|record| record.id == key.id()));
    Ok(())
}
```

This recovers a declaration in memory. It neither runs the check nor authorizes
the prover to assume the key. See [scope identity](assertion-facts.md#scope-identity)
for cases where an equivalent scope changes the ID, [declined shapes](assertion-facts.md#what-is-declined-and-why)
for reasons a check can go unmined, and [contract selection](contracts.md) for proof admission.
