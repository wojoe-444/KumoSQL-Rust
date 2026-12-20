# Assertion audit

`kumosql assertions <project-dir>` answers three questions about the assertions a Dataform project declares. It reads the project and the documents you name, runs nothing and writes nothing. The report is `kumosql/assertions/v1` (`kumosql schema assertions`). The library is `kumosql_analysis::assertion_audit` over [`assertion_facts`](assertion-facts.md).

```console
$ kumosql assertions . --documented-keys docs/tables --contracts contracts.yaml --pretty
```

## 1. Every declared assertion is mined or has a reason

`assertions` has one entry per declared assertion: each `nonNull`, `uniqueKey`/`uniqueKeys` and `rowConditions` claim, the top-level merge `uniqueKey` of an incremental table, and each assertion action. An entry has a `status`:

| `status` | Meaning |
| --- | --- |
| `mined` | Every part was read as a fact (`facts` lists their ids) |
| `partly_mined` | Some checks of an assertion action (the branches of a `UNION ALL`) were read and some were declined |
| `unmined` | Nothing was read; `reasons` says why |

and `reasons`, each with a `code`:

| `code` | Why |
| --- | --- |
| `unsupported_shape` | The query has a shape that is not read exactly: a join, `LIMIT`, a derived table, a grouping or set operation outside the [recognized shapes](assertion-facts.md#what-each-shape-means), `NOT IN`, no `WHERE` |
| `computed_row_condition` | A condition computes a value a fact predicate cannot state exactly: a function, `CASE`, a cast, `LIKE`, `*`, `/`, a float or date literal |
| `ambiguous_scope` | A column is not tied to one table where several are in scope |
| `unresolved_expression` | A claim or query holds a Dataform expression that was not resolved (`vars.x`) |
| `unreadable_config` | The `assertions` block is not an object literal |
| `not_checked` | The merge `uniqueKey` of an incremental table: Dataform does not check it |
| `invalid_assertion` | The declaration is malformed (an empty key, no condition) |
| `unparsable_sql` | The SQL or a condition did not parse |
| `disabled` | The assertion is disabled: it checks nothing and admission ignores its fact |
| `disabled_computed` | `disabled` is computed, so the assertion may not run |

`disabled` and `disabled_computed` are notes: a disabled assertion can still be `mined` (its fact is kept with disabled evidence). A reason also keeps the miner's finer `unmined` code and a sentence that names a kind of construct, never SQL text or a literal. `summary` counts the statuses and each reason.

Nothing is dropped silently: `every_declared_assertion_is_mined_or_has_a_reason` in the tests checks that every entry is either `mined` with facts or carries a reason other than a disabled note.

## Computed row conditions

A `rowConditions` entry is the condition every row must meet. Dataform lists the rows where `NOT (condition)` is `TRUE`, so **only `FALSE` violates**: a row for which the condition is `UNKNOWN` (a `NULL` operand) passes. The fact mined from it is a row predicate that [permits `UNKNOWN`](facts.md), so it never implies a column is non-null and is never stronger than the assertion.

| Written as | Fact predicate |
| --- | --- |
| `a >= 0`, `a <= b`, `a <> b` | the comparison, over a column and a literal or two columns |
| `status IN ('open', 'closed')`, `code NOT IN (1, 2)` | `IN` over literals, with its `NULL` rules (a `NULL` in the list makes `NOT IN` never `TRUE`) |
| `col IS NULL OR col >= 0` | `OR` of the two, in Kleene logic: `FALSE` only when both are `FALSE` |
| `a + b = c`, `a - b >= 0`, `total = (net + tax) - discount` | `+` and `-` over columns and `INT64` literals, as the operand of a comparison; the sum is `NULL` when an operand is |

Everything else is declined with `computed_row_condition` and is never approximated: a function (`LOWER(x)`, `ABS(x)`), `CASE`, `CAST`, `LIKE`, a subquery, `*`, `/`, arithmetic on a string, boolean or `NULL` literal, a float or date literal, an `IN` list of columns, a bare sum (`a + b`) that is not a condition. An `INT64` overflow is an error in BigQuery, which fails the assertion query instead of listing a row; the fact says nothing about it.

Fixtures for each pattern, with a near miss that must stay declined, are in `crates/kumosql-analysis/tests/integration/assertion_audit.rs`. `crates/kumosql/tests/computed_row_conditions.rs` renders each fact as the check KumoSQL generates, mines it back to the same fact and runs it over every small instance: the check lists a row exactly when the fact is violated.

## Documented keys

A key written in documentation must have a `uniqueKey` and a `nonNull` for each key column on the model, declared and enabled. Documents are Markdown files with YAML front matter, or YAML files; either way the keys are a `keys` mapping:

```yaml
---
keys:
  core.orders: [order_id]                  # one key of one column
  core.order_items: [[order_id, line_no]]  # one key of two columns
  core.customers: [customer_id, [email]]   # two keys
---
# Orders and customers
...
```

The value of a table is a list; each item is a column name (a key of that column) or a list of column names (one composite key). The table is resolved like a table reference in SQL (`dataset.table` or `project.dataset.table`). Column names are compared case-insensitively. The same pages may also carry a `descriptions` mapping of table names to text (`core.orders: One row per placed order.`). `assertions` ignores it; [`to-sqlx --project`](cli.md#following-a-project---project) uses it as the description of a model it generates for that table. A file with no `keys` documents none and is fine; a Markdown file without front matter is skipped. A path given to `--documented-keys` (or listed under `documented_keys` in [`kumosql.yaml`](config.md)) may be a file or a folder; a folder is read recursively for `.md`, `.markdown`, `.yaml` and `.yml` (up to 5,000 files of at most 1 MiB, skipping hidden folders and `node_modules`). A file that cannot be read as keys is listed under `docs.problems` with a reason that names no content, and the run continues.

When documents were scanned and none of them holds a `keys:` block (a folder with no keys, a Markdown file without front matter, `keys: {}`), the report carries a `hints` entry with the code `no_documented_keys`. It holds the number of files scanned (`files_scanned`), a fixed message and the expected block shape in `example`; it never quotes a file name or content. The hint is left out, and `hints` with it, when at least one file documents keys, and when no document is given.

```json
"hints": [{"code": "no_documented_keys", "message": "The scanned files hold no `keys:` block, ...", "files_scanned": 3, "example": "---\nkeys:\n  dataset.orders: [order_id]\n  dataset.order_items: [[order_id, line_no]]\n---"}]
```

Each documented key gets one of these statuses in `documented_keys`:

| `status` | Meaning |
| --- | --- |
| `declared` | An enabled unique key on exactly these columns, unscoped, and an enabled unscoped `nonNull` for each |
| `missing_unique` | No such unique key (a key declared but disabled, on other columns or only on some rows does not count; `detail` says which) |
| `missing_non_null` | The unique key exists, but a key column has no `nonNull` (`detail` lists the columns) |
| `model_not_found` | The table is not a model of the project, or its name matches several |

Only assertions that run count. A disabled one, or one whose `disabled` is computed, checks nothing.

## Expected checks against declared assertions

`round_trip` compares the checks KumoSQL would generate with the facts the declared assertions mine to. A check is a function of its fact, so the comparison is between facts (what a generated check would assert is what mining it gives back). The expected facts are:

* for each documented key whose model was found: a null-safe unique key and a `NOT NULL` for each column (what Dataform's `uniqueKey` and `nonNull` check);
* with `--contracts`, each enabled unique, not-null and row-predicate fact of the manifest (or saved `facts` report). Contract relations must be project keys (`project.dataset.table`, lower case), as `facts` writes them. `contracts_not_compared` counts the others.

Each line of `items` is one of:

| `status` | Meaning |
| --- | --- |
| `matched` | Expected and declared: the same fact |
| `missing` | Expected and not declared (the `note` says when a disabled assertion for it exists) |
| `extra` | Declared and not expected, on a table that has expectations |
| `weaker` | Declared, but provably weaker than the expected check |

`weaker` is conservative. It needs the declared assertion to be implied by the expected one and not to imply it, from the two facts alone:

* the same key on a **superset** of the expected columns (unique on `(order_id, line_no)` when `order_id` is documented);
* the same check on **some rows** where the expectation covers all of them (a filtered scope);
* a SQL-matching key where a null-safe one is expected, on a column that no enabled `nonNull` covers;
* a row condition that lets `UNKNOWN` through where the expected one does not (a Dataform `rowConditions` against a contract that rejects `UNKNOWN`).

Any other difference (a key on fewer columns, another key, another predicate) is `missing` for the expectation and `extra` for the declaration, never `weaker`.

`extra` is limited to tables that have expectations: an assertion on a table nothing says anything about is not drift. A disabled assertion neither satisfies an expectation nor is extra.

## From Rust

```rust
use kumosql::analysis::assertion_audit::{audit, parse_documented_keys, AuditInput};
use kumosql::analysis::assertion_facts::mine_pipeline_entries;

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let pipeline = kumosql::pipeline::load_sqlx_project(std::path::Path::new("."), None)?;
let (mined, entries) = mine_pipeline_entries(&pipeline);
let text = std::fs::read_to_string("docs/tables.md")?;
let documented = parse_documented_keys("docs/tables.md", &text)?;
let report = audit(&AuditInput {
    pipeline: &pipeline,
    mined: &mined,
    entries: &entries,
    documented: &documented,
    contracts: &[],
    contracts_not_compared: 0,
});
for key in &report.documented_keys {
    println!("{} {:?}", key.table, key.status);
}
# Ok(())
# }
```

Python: `kumosql.assertions(project_dir, documented_keys=[...], contracts=None)`.
