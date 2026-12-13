# Typed business checks

Some business rules are not one [fact](facts.md): "a product has one price at a time" or "an invoice total equals its lines". `kumosql-checks` (`kumosql::checks`) has a typed input for each of them, in its own module, and turns it into one BigQuery query that returns **zero rows exactly when the rule holds** on the data it reads. Like [violation SQL](violation-sql.md), this is text only: nothing is executed, no connection is opened, and generating a query is not evidence that it ran.

```text
cargo run -p kumosql-checks --example business_checks
```

| Module | Input | Rule |
| --- | --- | --- |
| `periods` | `PeriodOverlap { table, entity, start, end, null_start, null_end }` | Half-open periods `[start, end)` of one entity never share a point |
| `reconciliation` | `InvoiceReconciliation { headers, lines, tolerance }` | Each header total equals the sum of its lines, within an absolute tolerance |

Both return `Result<BusinessCheckSql, TypedCheckError>`. `BusinessCheckSql { kind, description, sql, columns }` has `.standalone()` for a commented script ending in a semicolon. Each returned row is one violation, named in its `violation` column. `TypedCheckError::InvalidInput { field, reason }` names the input field and the rule it breaks. It never includes table names, column names or values.

Both inputs are strict when serialized with serde: every field except the ones documented as optional is required (neither has optional fields today), unknown fields are rejected, and enums are `snake_case` strings. The JSON below is what a caller supplies. There is no CLI or Python entry point yet; that is tracked in #407.

## Effective periods do not overlap (`periods`)

A pricing table keeps one row per price version:

| product_id | region | valid_from | valid_to |
| --- | --- | --- | --- |
| 1 | EU | 2024-01-01 | 2024-04-01 |
| 1 | EU | 2024-04-01 | `NULL` |
| 1 | EU | 2024-03-01 | 2024-03-15 |

```json
{
  "table": "my-project.pricing.product_prices",
  "entity": ["product_id", "region"],
  "start": "valid_from",
  "end": "valid_to",
  "null_start": "invalid",
  "null_end": "unbounded"
}
```

```rust
use kumosql::checks::periods::{NullBound, PeriodOverlap};

let check = PeriodOverlap::new(
    "my-project.pricing.product_prices",
    ["product_id", "region"],
    "valid_from",
    "valid_to",
)
.null_start(NullBound::Invalid)   // the default
.null_end(NullBound::Unbounded)   // the default: NULL `valid_to` is the current price
.violation_sql()?;
```

Columns: the entity columns, then `violation` and `violation_count`. On the table above the query returns one row, `1, EU, overlap, 1`: the promotion row sits inside the first period. Without the third row it returns nothing. The first two rows are adjacent, and adjacent periods do not overlap.

| `violation` | When | `violation_count` |
| --- | --- | --- |
| `null_entity` | an entity column is `NULL` | rows |
| `null_start` / `null_end` | that bound is `NULL` and its convention is `invalid` | rows |
| `invalid_bounds` | both bounds present and not `start < end`: an empty period `[a, a)`, a reversed one, or values that do not compare | rows |
| `overlap` | well-formed rows of one entity share a point: nested, identical, duplicated or open-ended periods | unordered overlapping pairs |

`unbounded` makes a `NULL` start earlier than every value and a `NULL` end later than every value, so two open-ended "current" rows of one entity overlap. Entity columns are compared with `=`, so a `NaN` key never matches, and array or struct keys are not supported.

**Where it withholds a conclusion.** A malformed row (`null_*`, `invalid_bounds`) is reported and **not compared** with the other rows. A reversed period `[2024-06-01, 2024-03-01)` is not reinterpreted as `[2024-03-01, 2024-06-01)`, and no overlap is inferred from it. Fix or exclude the row and run the check again.

The overlap search is a self-join within each entity: its cost grows with the square of the number of versions of one entity.

## Invoice totals reconcile with line items (`reconciliation`)

```json
{
  "headers": {"table": "my-project.billing.invoices", "key": ["invoice_id"], "amount": "total_amount"},
  "lines": {"table": "my-project.billing.invoice_lines", "key": ["invoice_id"], "amount": "line_amount"},
  "tolerance": "0.01"
}
```

```rust
use kumosql::checks::reconciliation::{AmountSource, InvoiceReconciliation, Tolerance};

let check = InvoiceReconciliation::new(
    AmountSource::new("my-project.billing.invoices", ["invoice_id"], "total_amount"),
    AmountSource::new("my-project.billing.invoice_lines", ["invoice_id"], "line_amount"),
    "0.01".parse::<Tolerance>()?,
)
.violation_sql()?;
```

Keys may be composite (`["company_id", "invoice_no"]`) and are matched with the other side by position. Output uses the header key names. Each side is aggregated on its own before the two are matched, so a header is never multiplied by its number of lines. Columns: the key columns, `violation`, `header_rows`, `line_rows`, `header_total`, `line_total`, `difference` (`header_total - line_total`). A side that is absent reads `NULL`.

| `violation` | When |
| --- | --- |
| `null_header_key` / `null_line_key` | a key column is `NULL`; those rows match nothing and are reported only this way |
| `missing_lines` | a header has no lines. An empty invoice is reported, not read as a zero total |
| `missing_header` | lines have no header |
| `duplicate_header` | more than one header row for a key |
| `null_header_amount` / `null_line_amount` | an amount is `NULL` |
| `total_mismatch` | exactly one header, no `NULL` amounts, and `ABS(header_total - line_total) > tolerance` |

With header `10.00` and lines `6.00` and `3.99`, the difference is exactly the tolerance and the invoice passes. With lines summing to `9.98` it is reported as `total_mismatch` with `difference = 0.02`. Negative (credit) lines are summed like any other.

**Where it withholds a conclusion.** For an invoice with duplicate headers or a `NULL` amount, the totals are **not compared**: the duplicate or the `NULL` is reported instead of a `total_mismatch`, because no single comparison would be honest. `NULL` is never read as zero.

`tolerance` is a non-negative decimal **string** with no sign, exponent or spaces, at most 29 integer digits and at most 9 significant fractional digits, so it fits BigQuery `NUMERIC` without rounding. A JSON number is rejected. It is rendered as `CAST('0.01' AS NUMERIC)`. Amounts are summed and compared in the column's own type: the result is exact for `NUMERIC`, `BIGNUMERIC` and `INT64` columns and not for `FLOAT64`, which the check cannot correct.

## Limits on trust

- A query is a rule's **check**, not its result. A zero-row result is evidence about the data it read at the time it ran. It says nothing about later loads, and nothing at all if the query was never run.
- Neither rule is admitted as a proof premise, and neither is a [fact](facts.md) the prover can use. Proof coverage is tracked separately (#408, #410).
- How these checks are verified: `crates/kumosql-checks/tests/periods.rs` and `tests/reconciliation.rs` run the generated SQL on the in-repo evaluator. On every small instance (over 26,000 period bags across the four `NULL` conventions, and over 9,000 header and line bag pairs across two tolerances), it must return exactly the rows that a direct reference model of the rule predicts. Targeted tests cover adjacency, nested, identical and open periods, malformed rows, tolerance equality, negative amounts, fanout, duplicate headers, `NULL` amounts and missing sides. The evaluator models a subset of BigQuery. Results on BigQuery itself are not tested here.
