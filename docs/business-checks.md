# Typed business checks

Some business rules are not one [fact](facts.md): "a product has one price at a time" or "an invoice total equals its lines". `kumosql-checks` (`kumosql::checks`) has a typed input for each of them, in its own module, and turns it into one BigQuery query that returns **zero rows exactly when the rule holds** on the data it reads. Like [violation SQL](violation-sql.md), this is text only: nothing is executed, no connection is opened, and generating a query is not evidence that it ran.

```text
cargo run -p kumosql-checks --example business_checks
```

| Module | Input | Rule |
| --- | --- | --- |
| `periods` | `PeriodOverlap { table, entity, start, end, null_start, null_end }` | Half-open periods `[start, end)` of one entity never share a point |
| `reconciliation` | `InvoiceReconciliation { headers, lines, tolerance }` | Each header total equals the sum of its lines, within an absolute tolerance |
| `asof` | `AsOfJoin`, recorded `OverlapRun`s, `AsOfContext` | Not a check: a diagnosis that bounds an as-of join's matches per probe row by one from a passing period-check run |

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

### Using a passing run in an as-of join (`asof`)

An as-of join attaches to each order the price valid when it was placed:

```sql
FROM orders AS o
LEFT JOIN `my-project.pricing.product_prices` AS p
  ON o.product_id = p.product_id AND o.region = p.region
  AND (p.valid_from IS NULL OR p.valid_from <= o.ordered_at)
  AND (p.valid_to IS NULL OR o.ordered_at < p.valid_to)
```

`asof::diagnose` takes the join, the caller's records of runs of the period check, and a context (the snapshot the join reads or the current time). It returns `matches: at_most_one` only when a run of the check over exactly the joined table, entity columns and bound columns **returned zero rows** on the data the join reads. A `LEFT` as-of join then returns exactly one row per order and cannot fan out.

The three inputs serialize strictly like the checks above; the object below only groups them; it is not a request type, and there is no CLI entry point yet.

```json
{
  "join": {
    "table": "my-project.pricing.product_prices",
    "keys": [{"probe": "product_id", "entity": "product_id"}, {"probe": "region", "entity": "region"}],
    "start": "valid_from", "end": "valid_to", "probe_time": "ordered_at",
    "lower": "inclusive", "upper": "exclusive", "null_bounds": "unbounded"
  },
  "runs": [{"check": {"table": "my-project.pricing.product_prices", "entity": ["product_id", "region"], "start": "valid_from", "end": "valid_to", "null_start": "invalid", "null_end": "unbounded"}, "result": "passed", "snapshot": "2024-06-30", "observed_at": 1719790000}],
  "context": {"snapshot": "2024-06-30", "now": 1719800000, "max_age_seconds": 86400}
}
```

```rust
use kumosql::checks::asof::{diagnose, AsOfContext, AsOfJoin, MatchBound, OverlapRun};

let join = AsOfJoin::half_open(
    "my-project.pricing.product_prices",
    [("product_id", "product_id"), ("region", "region")],
    "valid_from",
    "valid_to",
    "ordered_at",
);
let run = OverlapRun::passed(check_rule, observed_at).on_snapshot("2024-06-30");
let diagnosis = diagnose(&join, &[run], &AsOfContext::on_snapshot("2024-06-30", now))?;
assert_eq!(diagnosis.matches, MatchBound::AtMostOne);
```

The result has `matches` (`at_most_one` or `unknown`), `coverage` (always `not_established`), `admitted_run`, `assumptions` (`unchanged_since_run` for a live-data run), `reasons` with a code per ignored run or withheld conclusion, and `model`, the Lean theorems behind the conclusion.

**Non-overlap is not coverage.** The diagnosis never says an order has exactly one price. An order in a gap between periods, before the first `valid_from`, at or after an exclusive `valid_to`, with a `NULL` `ordered_at`, or of a product with no prices matches nothing, so an `INNER` as-of join can drop it. A join that compares `NULL` bounds plainly (`p.valid_to > o.ordered_at`) also drops the current, open-ended price.

**Where it withholds a conclusion** (`matches: unknown`, with a reason code):

| Code | When |
| --- | --- |
| `no_evidence` | no run was supplied. Generated SQL is not evidence that a check ran |
| `closed_interval` | both edges inclusive: `[2024-01-01, 2024-04-01)` and `[2024-04-01, ...)` pass the check, and an order at `2024-04-01` matches both under `<=` and `<=` |
| `other_rule` | the run checked another table, other bound columns, or other entity columns than the join equates (for example the check was per `(product_id, region)` but the join only equates `product_id`) |
| `repeated_entity` | the join equates one entity column more than once |
| `failed` | an applicable run found violations, even next to a pass, unless a pinned snapshot shows it read other data |
| `different_snapshot`, `stale`, `from_future`, `inconclusive` | the run did not read the data the join reads, is older than `max_age_seconds` (live data only), is dated after `now`, or did not complete |

The run's own `NULL` conventions do not matter: under `invalid` a pass means there are no `NULL` bounds, and under `unbounded` the join reads a `NULL` bound as open or never matches it. Keys are compared with SQL `=`; `IS NOT DISTINCT FROM` is not modeled. Table paths and column names must match the run's exactly as text; KumoSQL cannot tell whether a path resolves to the same table for both, so use fully qualified paths. The bounds and the probe time must compare in one order (one type, or a coercion such as `DATE` to `TIMESTAMP`). Messages never contain table names, column names or values.

`experiments/lean-joins/AsOf.lean` proves the argument for a model of the check's pass and of the join (`AsOf.atMostOne`, `AsOf.leftRows_preserved`) and decides the counterexamples above. `crates/kumosql-checks/tests/asof.rs` runs the check and the join on the evaluator for every small bag the check passes, under all eight join shapes, and finds no admitted shape with more than one match per order and closed shapes with two.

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
- Neither rule is admitted as a proof premise, and neither is a [fact](facts.md) the prover can use. The one use of a period-check run is the as-of diagnosis above, which bounds matches and nothing else. Proof coverage for reconciliation is tracked separately (#410).
- How these checks are verified: `crates/kumosql-checks/tests/periods.rs` and `tests/reconciliation.rs` run the generated SQL on the in-repo evaluator. On every small instance (over 26,000 period bags across the four `NULL` conventions, and over 9,000 header and line bag pairs across two tolerances), it must return exactly the rows that a direct reference model of the rule predicts. Targeted tests cover adjacency, nested, identical and open periods, malformed rows, tolerance equality, negative amounts, fanout, duplicate headers, `NULL` amounts and missing sides. The evaluator models a subset of BigQuery. Results on BigQuery itself are not tested here.
