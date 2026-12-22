# Relational checks: join match counts and disjoint keys

`kumosql::checks::relational` checks two relations against each other. It answers two business questions with a zero-row BigQuery query:

- **Does every order find exactly one customer?** `JoinMatchCheck` counts, for each child row, the parent rows a join would match, and reports counts outside the bounds you set.
- **Is any order both active and archived?** `DisjointKeysCheck` reports keys present on both sides.

Like [violation SQL](violation-sql.md), this module only renders text. It does not run a query, open a connection, read a file or load a project. Running the query is your decision, on your warehouse. Zero rows means the check holds **on the data the query ran against**. The generated text is not evidence that a check ran, and a passing run says nothing about tomorrow's data.

```text
cargo run -p kumosql-checks --example relational_checks
```

## What you supply

Each side is a `KeySide`: a relation, an optional filter (a [fact predicate](facts.md); rows where it is not `TRUE` are out of scope) and key columns. Columns are matched **by position** with the other side, so names may differ (`region, order_id` against `region_code, id`). Relations are written as table paths, or bound to one with `CheckOptions::bind`.

```rust
use kumosql::checks::relational::{DisjointKeysCheck, JoinMatchCheck, KeySide, MatchBounds};
use kumosql::checks::{CheckOptions, TableRef};
use kumosql::facts::{col, lit, Matching, Predicate};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = CheckOptions::new()
        .bind("orders", TableRef::table("my-project.sales.orders"))
        .bind("customers", TableRef::table("my-project.sales.customers"))
        .bind("archive", TableRef::table("my-project.archive.orders"));

    // Each order has exactly one current customer.
    let lookup = JoinMatchCheck::new(
        KeySide::new("orders", ["customer_id"]),
        KeySide::new("customers", ["customer_id"])
            .filter(Predicate::eq(col("is_current"), lit(true))),
    )
    .bounds(MatchBounds::exactly_one())
    .matching(Matching::Sql);
    println!("{}", lookup.violation_sql(&options)?.standalone());

    // No order is in both the active table and the archive.
    let archive = DisjointKeysCheck::new(
        KeySide::new("orders", ["region", "order_id"]),
        KeySide::new("archive", ["region_code", "id"]),
    );
    println!("{}", archive.violation_sql(&options)?.standalone());
    Ok(())
}
```

`MatchBounds` has `exactly_one()`, `at_most_one()` (a `LEFT JOIN` that never fans out), `at_least_one()` (an `INNER JOIN` that drops nothing), `none()` (an anti-join), `at_least(n)` and `between(min, max)`.

### JSON input

Every input type is serde-ready and strict: unknown fields are rejected at every level, so a misspelled option fails instead of being ignored. `matching` is required. `filter` defaults to `TRUE` and `bounds` to exactly one. A `RelationalCheck` is tagged by `check`:

```json
{
  "check": "join_match",
  "child": { "relation": "shop.sales.orders", "columns": ["customer_id"] },
  "parent": { "relation": "shop.sales.customers", "columns": ["customer_id"] },
  "matching": "sql",
  "bounds": { "min": 1, "max": 1 }
}
```

```json
{
  "check": "disjoint_keys",
  "left": { "relation": "shop.sales.orders", "columns": ["region", "order_id"] },
  "right": { "relation": "shop.archive.orders", "columns": ["region_code", "id"] },
  "matching": "sql"
}
```

`"max": null` or an absent `max` means no upper bound. The CLI and Python take these inputs, with an `id`, in a [business checks request](business-checks.md#one-request-from-the-cli-python-or-a-rust-host). The fixtures in `crates/kumosql-checks/tests/fixtures/relational` pair JSON inputs with the exact scripts they generate.

## What KumoSQL returns

| Check | Columns of each returned row |
| --- | --- |
| Join match | the distinct child key columns, `violating_rows`, `matches`, `violation` |
| Join match with `CheckOptions::identity(child, columns)` | the identity columns, the remaining key columns, `matches`, `violation`: one row per violating child row |
| Disjoint keys | the distinct left key columns, `left_rows`, `right_rows` |

`violation` is one of:

| Value | Meaning |
| --- | --- |
| `null_key` | SQL matching only: a key component is `NULL`, so the row matches nothing, and at least one match is required |
| `no_match` | no parent row matches, and at least one is required |
| `too_few_matches` | some parent rows match, but fewer than `min` |
| `fanout` | more parent rows match than `max` allows (with `max` 0, any match) |

Disjoint keys report key values and counts only, never other columns of the records. Count and reason columns get a trailing `_` when a key column already has the name, and internal aliases are renamed around your column names.

The Rust reference semantics are `JoinMatchCheck::evaluate` and `DisjointKeysCheck::evaluate` on an in-memory `Instance`. They return row indexes and counts, never values.

## SQL `NULL` behavior

`matching` decides how keys with `NULL` compare, on both checks:

- **`sql`**: `=`. A key with any `NULL` component matches nothing, as in a join. In a join-match check such a child row has 0 matches, so it violates any `min` of 1 or more and is reported as `null_key`. To exempt it, as a `MATCH SIMPLE` foreign key does, filter the child side on `key IS NOT NULL`. A `NULL` parent key is never matched. In a disjoint-keys check a `NULL`-containing key is never shared.
- **`null_safe`**: `IS NOT DISTINCT FROM`. `NULL` agrees with `NULL`, so a `NULL` order key matches `NULL` customer keys, and a `NULL` key present on both sides of a disjointness check is reported.

Filters follow the `WHERE` rule: a row whose filter is `FALSE` or `UNKNOWN` is out of scope. A parent filter limits what counts as a match, so it can create `no_match` violations. A child filter only removes rows from the check.

## Duplicates: sets and bags

**Join match counts are per child row.** The query counts in-scope parent rows per key first and joins each child row to at most one count, so duplicate child rows are never merged and never inflate each other's count. Two identical orders that each find one customer pass. `violating_rows` counts every violating child row, duplicates included. Duplicate parent rows are separate matches: two identical current customer rows make each of their orders fan out with `matches = 2`.

**Disjointness is a set property.** It holds or fails on which keys appear, not how often. Each shared key is reported once. `left_rows` and `right_rows` say how many in-scope rows carry it on each side. Duplicates within one side are not a violation; use a [unique fact](violation-sql.md) for that. A passing check does not imply that either side is unique, and it does not say the two sides together cover anything.

## From a passing check to `UNION` reasoning

`DisjointKeysCheck::fact` returns the `DisjointKeysFact` the check establishes, and `DisjointKeysCheck::from_fact` goes back. `kumosql::checks::violation_sql` on that fact renders the same query. Record a zero-row result as evidence on the fact's id; fact propagation can then use it to separate the branches of a `UNION` ([unions and partitions](facts.md#unions-and-partitions)).

Disjointness alone never makes a union unique. Each branch must also be unique on the key, and every pair of branches must be separated on columns the union keeps in the same output position. Under `sql` matching `NULL` keys can sit on both sides, which `UNION DISTINCT` would merge, so the `UNION ALL` equivalence also needs non-null key columns or `null_safe` matching. A passing check is evidence about the data it ran on, not about later loads.

## When KumoSQL withholds a conclusion

Each is a returned `RelationalError`, never an approximation:

- `EmptyKey`, `KeyArity`: a side has no key columns, or the two sides have different numbers of key columns. Incompatible arity is refused, not padded or truncated.
- `EmptyBounds`: `min` exceeds `max`, so nothing could pass.
- `VacuousBounds`: `min` 0 with no `max` would accept everything, so the check could never report.
- `Invalid`: an empty or control-character name, or an empty `IN` list in a filter.
- `Unsupported`: a relation bound to a Dataform reference. These checks are plain SQL only for now.
- `Eval`: the reference semantics were asked about a relation or column the instance lacks, or a filter compares mismatched types.

Error messages and descriptions name relations, columns, sides and counts. They never include filter literals or row values.

## Limits

- **Types.** Keys are compared with `=` or `IS NOT DISTINCT FROM`. Key columns of different types are a BigQuery error when the query runs. The reference semantics compare structurally and treat such values as unequal. Key types BigQuery cannot group (`ARRAY`, `STRUCT`, `JSON`, `GEOGRAPHY`) also fail at run time.
- **Collation.** Strings compare by the column's collation in BigQuery and by code point in the reference semantics.
- **Cost.** Each query scans both relations and groups one or both. Null-safe matching uses `IS NOT DISTINCT FROM`, which BigQuery may not run as a hash join.
- **Dataform.** The library functions of these two checks return plain SQL only. `kumosql business-checks` also returns each check as a Dataform assertion, with literal table paths ([Dataform assertions](business-checks.md#period-columns-against-a-calendar-calendar)).

## How it is verified

`cargo test -p kumosql-checks --test relational` runs with the in-repo evaluator (`kumosql_prover::eval`) and no warehouse:

- for each shape (every bound kind, both matchings, composite keys with a repeated column, filters on both sides, identity columns, a self-reference, partitions of one table), **every** small instance over `{NULL, 1, 2}` is checked, and the rows the SQL returns must equal what `evaluate` implies;
- adversarial cases: duplicate child and parent rows, `NULL` keys under both matchings, column names that collide with aliases and output names, quoting of hostile names, refusals, strict JSON rejection, and value-free diagnostics;
- the JSON fixtures must generate their stored scripts exactly.
