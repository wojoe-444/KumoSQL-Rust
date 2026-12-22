# Typed business checks

Some business rules are not one [fact](facts.md): "a product has one price at a time" or "an invoice total equals its lines". `kumosql-checks` (`kumosql::checks`) has a typed input for each of them, in its own module, and turns it into one BigQuery query that returns **zero rows exactly when the rule holds** on the data it reads. Like [violation SQL](violation-sql.md), this is text only: nothing is executed, no connection is opened, and generating a query is not evidence that it ran.

```text
cargo run -p kumosql-checks --example business_checks
```

| Module | Input | Rule |
| --- | --- | --- |
| `periods` | `PeriodOverlap { table, entity, start, end, null_start, null_end }` | Half-open periods `[start, end)` of one entity never share a point |
| `reconciliation` | `InvoiceReconciliation { headers, lines, tolerance }` | Each header total equals the sum of its lines, within an absolute tolerance |
| `calendar` | `PeriodCalendar { rule, table, period, entity, calendar, .. }`, `CalendarIntegrity { calendar }` | A period column is complete, unduplicated, continuous and fresh against an ISO, fiscal or table calendar |
| `asof` | `AsOfJoin`, recorded `OverlapRun`s, `AsOfContext` | Not a check: a diagnosis that bounds an as-of join's matches per probe row by one from a passing period-check run |

Each returns `Result<BusinessCheckSql, TypedCheckError>`. `BusinessCheckSql { kind, description, sql, columns }` has `.standalone()` and `.dataform_assertion(name)` for a commented script ending in a semicolon. Each returned row is one violation, named in its `violation` column. `TypedCheckError::InvalidInput { field, reason }` names the input field and the rule it breaks. It never includes table names, column names or values.

The inputs are strict when serialized with serde: every field except the ones documented as optional is required (only the calendar rules have optional fields, `from`, `to` and `max_lag`, and a rule is refused fields it does not use), unknown fields are rejected, and enums are `snake_case` strings. The JSON below is what a caller supplies. To run these and the [relational checks](relational-checks.md) from the command line, Python or another host, put them in [one request](#one-request-from-the-cli-python-or-a-rust-host).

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

The three inputs serialize strictly like the checks above; the object below only groups them; it is not a request type. [`kumosql asof-check`](cli.md) takes the join and the recorded runs as options and prints the check and the diagnosis.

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

### What a zero-row result establishes (`exact_totals`)

A zero-row result with a positive tolerance does not mean the totals are equal. `exact_totals` says what zero rows *would* establish, given the SQL types the caller declares for the two amount columns. KumoSQL does not read the schema.

```rust
use kumosql::checks::reconciliation::AmountType;

// `rule` is the `InvoiceReconciliation` above, before `.violation_sql()`.
let reading = rule.exact_totals(AmountType::Numeric, AmountType::Numeric)?;
// With tolerance "0.01": Withheld { reasons: [NonzeroTolerance] }
```

```json
{"reading": "exact", "premises": ["one_header_per_invoice", "every_header_has_lines", "every_line_has_header", "non_null_keys", "non_null_amounts", "exact_amounts", "key_equality", "complete_run"]}
{"reading": "withheld", "reasons": [{"reason": "nonzero_tolerance"}, {"reason": "inexact_amount", "side": "lines"}]}
```

It returns `exact` only when the tolerance is `0` and both types are `int64`, `numeric` or `bignumeric`. Zero rows then establish, on the data the query read, that every invoice has one header whose amount equals the exact sum of its lines. The sum of all header amounts then equals the sum of all line amounts. Each premise reports how it is met (`TotalsPremise::basis`):

| Premise | Basis | Discharged when these `violation`s are absent |
| --- | --- | --- |
| `one_header_per_invoice` (grain) | checked | `duplicate_header` |
| `every_header_has_lines`, `every_line_has_header` (coverage) | checked | `missing_lines`, `missing_header` |
| `non_null_keys` | checked | `null_header_key`, `null_line_key` |
| `non_null_amounts` | checked | `null_header_amount`, `null_line_amount` |
| `exact_amounts` (arithmetic) | declared | Sums and differences are exact, and overflow is a query error rather than a wrong total. |
| `key_equality` | assumed | `=` on non-NULL keys matches the groups `GROUP BY` forms on each side. Review `FLOAT64` and collated keys. |
| `complete_run` | assumed | The query ran once to completion and returned zero rows. |

Otherwise it returns `withheld` with every reason, in order:

- `nonzero_tolerance`: zero rows bound each invoice's difference, which is not equality. The bound does not carry to grand totals either: three invoices each `0.01` short pass a `0.01` tolerance with grand totals `0.03` apart.
- `inexact_amount` for each `float64` side. `1e16 + 1` rounds to `1e16` in `FLOAT64`, so the check passes a header of `1e16` against lines `1e16` and `1`.

**Rounding counterexample.** Lines `0.333`, `0.333` and `0.334` reconcile exactly with a header of `1.00`. If a load rounds each line to cents first, they become `0.33` three times and sum to `0.99`, although the rounded total is still `1.00`. A `0.01` tolerance hides the lost cent. With tolerance `0` the check reports it as `total_mismatch` with `difference = 0.01`. The exact reading concerns the stored amounts. It cannot detect rounding that happened before the data was stored.

In a [request](#one-request-from-the-cli-python-or-a-rust-host), declare the two types on the check, and its answer has the reading as `exact_totals`:

```json
{"id": "invoices_match_their_lines", "check": "invoice_reconciliation", "headers": {...}, "lines": {...}, "tolerance": "0", "amount_types": {"headers": "numeric", "lines": "numeric"}}
```

## Period columns against a calendar (`calendar`)

Reporting tables keyed by week or fiscal period break quietly when a period is missing, repeated or out of sequence, and a retail calendar with 53-week years makes a hand-written check wrong once every five or six years. `calendar::PeriodCalendar` generates one zero-row query per rule over a table and period column. The calendar says what a period is and which period follows which. Nothing in the SQL adds seven days and assumes 52 weeks a year.

| Rule | Input | Rows returned (`violation`) |
| --- | --- | --- |
| `coverage` | `from`, `to` (dates) | each calendar period overlapping the range that has no row (`missing_period`); `range_outside_calendar` when a fiscal or table calendar does not reach the range, since periods it does not define cannot be judged |
| `duplicates` | `entity` | each (entity, period) with more than one row (`duplicate_period`, `violation_count` rows) |
| `continuity` | `entity` | each hole between two consecutive present periods of one entity (`gap`, `violation_count` periods missing); rows with a `NULL` period (`null_period`) or in no calendar period (`outside_calendar`) |
| `freshness` | `max_lag` (periods) | one row when the latest period trails the period holding today by more than `max_lag` periods (`stale`); `no_periods` for a table without dated rows; `today_outside_calendar` when the calendar does not reach today |

`coverage` and `freshness` are per table and take no `entity` (omit it or pass `[]`). A rule that is given a field it does not use is refused, so a typo cannot silently weaken a check. `NULL` entity values group together. A row is matched to its period by date, so several rows inside one week are one period for `duplicates` and `continuity`.

The calendar (`calendar.type`):

| Type | Definition | Period label (`period_key`) |
| --- | --- | --- |
| `iso_week` | ISO 8601 weeks, Monday to Sunday, generated over the dates the rule reads. Whether a year has 52 or 53 weeks comes from `EXTRACT(ISOYEAR ...)` and `EXTRACT(ISOWEEK ...)`. | `2020-W53` |
| `fiscal_year_starts` | The start date of each week-aligned fiscal year, then the start of the year after the last (`year_starts`, ascending). A year runs to the day before the next start. A 53-week year is two start dates 371 days apart. Retail 4-5-4, 4-4-5 and 5-4-4 calendars group weeks into months without changing which weeks exist, so one definition serves them all. | the calendar year of the year's start and the week in the year: `2024-W53` |
| `table` | A calendar table: `table`, `key`, `start`, `end` (inclusive), and `period_value`: whether the checked column holds a `date` inside the period or the calendar `key`. Any granularity, including fiscal months. | the table's `key` |

Periods are numbered by the calendar's own order, and two periods are consecutive when their numbers differ by one. For a 53-week fiscal year that makes week 53 a real period: a table that skips it has a `gap`. `fiscal_years()` returns the week count each date range gives (`[52, 53, 52]` for `2023-01-30, 2024-01-29, 2025-02-03, 2026-02-02`), and a `business-checks` answer has them as `fiscal_years` of the check, so a wrong date shows. Start dates that are not whole weeks apart, not ascending or not real dates are refused, and so is a year longer than 60 weeks, which is a guard against a mistyped date and not an assumption that years have 52 or 53 weeks.

```json
{
  "id": "weekly_sales_fiscal_weeks_are_continuous",
  "check": "period_calendar",
  "rule": "continuity",
  "table": "shop.weekly_sales",
  "period": "sales_date",
  "entity": ["store_id"],
  "calendar": {"type": "fiscal_year_starts", "year_starts": ["2023-01-30", "2024-01-29", "2025-02-03", "2026-02-02"]}
}
```

```rust
use kumosql::checks::calendar::{CalendarSource, PeriodCalendar};

let check = PeriodCalendar::continuity("shop.weekly_sales", "sales_date", ["store_id"], CalendarSource::IsoWeek)
    .violation_sql()?;
```

A store with rows in weeks `2024-W52` and `2025-W01` but none in the 53rd week `2024-W53` is reported as `7, gap, 2024-W52, 2025-W01, 1`: the last present period before the hole, the next one and the number of periods between them.

**Today.** `freshness` reads `CURRENT_DATE()` (UTC). The same data can pass today and fail next week, and the description, script header and Dataform comment say so. A latest period after today is not stale. Every other rule depends only on the data.

**A calendar table has to be sound.** A duplicated, overlapping or holed calendar table would make every result wrong, so `calendar_integrity` checks it: `null_value`, `reversed_period`, `duplicate_key`, `overlapping_period` and `gap_before_period` (a period that does not start the day after the previous one ends). Only a calendar table can be checked: ISO and `fiscal_year_starts` calendars are consecutive by construction.

**Dataform assertions.** In a `business-checks` answer every check carries an `assertion` with `name`, `file_name` and `source`. The source is a SQLX assertion in the usual form: a `config` block with `type: "assertion"`, `name` (`kumosql_` and the check id, with other characters written as `_`) and `description`, then a comment header and the query without a semicolon. A Dataform assertion passes when its query returns no rows. Put the file at `definitions/assertions/<file_name>`. The text is returned and never written: KumoSQL writes no file, and placing it is yours to do after review. Tables are literal quoted paths, as in the request, so the file declares no `ref()` dependency. When a table or column name holds text SQLX would reinterpret (`${`, a backslash), `assertion` is absent and `assertion_error` says why; the plain query is still produced. When two ids give the same assertion name, a calendar check is refused, and any other check has `assertion_error` in place of the second assertion.

**How it is verified.** `crates/kumosql-api/tests/calendar_checks.rs` runs the generated SQL on the in-repo evaluator (with its clock pinned for freshness) over invented tables: an ISO year with week 53, a fiscal calendar with a 53-week year given by start dates and by a calendar table (matched by date and by key), missing, duplicated, `NULL` and out-of-calendar periods, staleness counted in periods, and the assertion text. Every statement passes `validate_readonly_query`. Results on BigQuery itself are not tested here. [docs/examples/calendar-checks-request.json](examples/calendar-checks-request.json) is a request with one of each rule.

## One request from the CLI, Python or a Rust host

`kumosql business-checks` takes the four typed checks (`join_match` and `disjoint_keys` from [relational checks](relational-checks.md), `period_overlap` and `invoice_reconciliation` above) in one strict, versioned request, and returns one query per check. [docs/examples/business-checks-request.json](examples/business-checks-request.json) is a complete request for a small shop:

```json
{
  "request": "kumosql/business-checks-request/v1",
  "checks": [
    {"id": "orders_have_one_current_customer", "check": "join_match", "child": {...}, "parent": {...}, "matching": "sql", "bounds": {"min": 1, "max": 1}},
    {"id": "live_orders_are_not_archived", "check": "disjoint_keys", "left": {...}, "right": {...}, "matching": "sql"},
    {"id": "one_price_at_a_time", "check": "period_overlap", "table": "shop.pricing.product_prices", ...},
    {"id": "invoices_match_their_lines", "check": "invoice_reconciliation", "headers": {...}, "lines": {...}, "tolerance": "0.01"}
  ]
}
```

Each entry is the check's own JSON input (as above and in [relational checks](relational-checks.md#json-input)) plus a `check` kind and a unique `id`. A `join_match` check can also have `identity`, the child columns that name a row (`"identity": ["order_id"]`), which come first in its output. An `invoice_reconciliation` check can have `amount_types` (see [`exact_totals`](#what-a-zero-row-result-establishes-exact_totals)). The same request gives the same document from every host:

```sh
kumosql business-checks docs/examples/business-checks-request.json --offline --pretty
cat request.json | kumosql business-checks -
```

```python
import kumosql

doc = kumosql.business_checks("docs/examples/business-checks-request.json")  # or a dict
for check in doc["checks"]:
    print(check["id"], check["columns"])
    # check["script"] is a commented script; check["sql"] the bare query
```

```rust
let doc = kumosql_api::business_checks_json(&std::fs::read_to_string("request.json")?)?;
print!("{}", kumosql_api::render(&doc, false));
```

The answer is a `kumosql/business-checks/v1` document (`kumosql schema business-checks`). Each entry of `checks` has the request's `id`, the `kind`, a `description`, the bare `sql`, its output `columns`, a `script` with a comment header, and an `assertion` (or an `assertion_error` that says why there is none). The `sql`, `columns` and `script` are exactly what the library function of that check returns. `executed` is always `false`: **nothing is run**. KumoSQL opens no connection, and the document is not evidence that any rule holds. Run the queries on your own warehouse when you choose; zero rows means the rule holds on the data the query read.

**Strict requests.** The request schema ships in `crates/kumosql-api/schemas/v1/requests/business-checks.schema.json` (`kumosql_api::BUSINESS_CHECKS_REQUEST_SCHEMA`). `request` must be exactly `kumosql/business-checks-request/v1`: a future incompatible format will have a new version, and this one is never guessed. The parser rejects unknown fields at any depth (including inside filter predicates), duplicate keys, arrays in place of objects, a JSON number for `tolerance`, unknown kinds, missing required fields (`matching`, `null_start`, `null_end`, ...), repeated or empty ids, and more than 256 checks or 1 MiB. The whole request is refused when any check is invalid, so a document always answers every check.

**Errors do not repeat the request.** A refused request is a `kumosql/error/v1` document of kind `bad_input` (exit status 2; `KumoSQLError` in Python). The message locates the problem by position and schema field only, for example ``checks[0]: the join_match check is missing field `matching` `` or ``checks[2]: invalid `entity`: columns must be distinct``. It never quotes table or column names, ids, filter literals or other values from the request.

## Limits on trust

- A query is a rule's **check**, not its result. A zero-row result is evidence about the data it read at the time it ran. It says nothing about later loads, and nothing at all if the query was never run.
- Neither rule is admitted as a proof premise, and neither is a [fact](facts.md) the prover can use. The one use of a period-check run is the as-of diagnosis above, which bounds matches and nothing else. `exact_totals` reads a reconciliation result the caller observes. It is never converted into a fact or premise. For reconciliation, [`InvoiceTotals.lean`](../experiments/sql-foundations/behavior/InvoiceTotals.lean) proves for an exact integer amount domain that zero rows with tolerance `0` hold exactly when the grain, coverage, NULL and per-invoice equality premises hold, and that they preserve the grand total. It also proves the tolerance drift and the rounding counterexample. The correspondence between that model and the generated SQL is checked only on small instances (`tests/reconciliation_totals.rs`), and BigQuery's numeric types are not modeled.
- How these checks are verified: `crates/kumosql-checks/tests/periods.rs` and `tests/reconciliation.rs` run the generated SQL on the in-repo evaluator. On every small instance (over 26,000 period bags across the four `NULL` conventions, and over 9,000 header and line bag pairs across two tolerances), it must return exactly the rows that a direct reference model of the rule predicts. Targeted tests cover adjacency, nested, identical and open periods, malformed rows, tolerance equality, negative amounts, fanout, duplicate headers, `NULL` amounts and missing sides. The evaluator models a subset of BigQuery. Results on BigQuery itself are not tested here.
