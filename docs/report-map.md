# Mapping a SQL report onto a Malloy model

`kumosql report-map` answers one offline question: **can this SQL report be run on the Malloy model we already have, and what is missing?**

```sh
kumosql report-map PROJECT_DIR --report daily_sales --models models --schema schema.json --pretty
```

- `PROJECT_DIR` is the Dataform project that holds the report.
- `--report` is the report model (its name or full key).
- `--models` is the folder of `.malloy` files. Without it, `semantic.models` of [`kumosql.yaml`](config.md) is used.
- `--schema` (or `schema` of `kumosql.yaml`) gives the columns of the warehouse tables. Without it the comparison query is not written, and reports that read `SELECT *` models may not be readable at all.
- `--compiled FILE` reads a compiled Dataform graph, and `--top N` keeps N ranked fields per column (default 3; the MCP tool allows 1 to 20).

The same answer comes from the Rust function `kumosql_api::report_map`, the MCP tool `report_map` and Python's `kumosql.report_map(project, report, models, schema=...)`.

## A worked example

The report:

```sql
WITH base AS (
  SELECT * FROM `acme-shop.staging.stg_orders` WHERE order_state != 'test'
)
SELECT
  DATE(TS) AS SALES_DATE,
  chan AS origin,
  SUM(amt) AS turnover,
  -- ... six more measures
  SUM(IF(order_state = 'paid', amt, NULL)) AS banked,
  SUM(disc) AS markdowns
FROM base
GROUP BY SALES_DATE, origin
```

The model:

```malloy
source: orders is bigquery.table('acme-shop.raw.orders') extend {
  dimension:
    order_day is created_ts::date
    sales_channel is channel
  measure:
    net_revenue is net_amount.sum()
    // ... other measures
}
```

The answer starts with `headline`:

> 8 of 10 columns proven, 1 likely, 1 with no measure yet. The draft compiles; whether it returns the report's rows is not proved.

`columns` then says for each column which field it is. The staging model's renames (`amt` is `net_amount`) are followed, so names do not have to match:

| Column | Label | Field | What is said |
| --- | --- | --- | --- |
| `turnover` | `proven` | `orders.net_revenue` | the definitions are equal |
| `banked` | `likely` | `orders.net_revenue` | the report sums only `status = 'paid'`; suggested: `measure: banked is net_amount.sum() { where: status = 'paid' }` |
| `markdowns` | `no_measure_yet` | none | suggested: `measure: markdowns is discount_amount.sum()` |

Each column that is not proven has a `check`: a query or a step that settles it.

`draft_malloy` is a `.malloy` file that runs the report on the model. It keeps the report's filter and grain and adds the missing measures to an `extend` of the source:

```malloy
import "orders.malloy"

source: daily_sales_orders is orders extend {
  measure:
    banked is net_amount.sum() { where: status = 'paid' }
    markdowns is discount_amount.sum()
}

run: daily_sales_orders -> {
  where:
    status != 'test' and status is not null
  group_by:
    SALES_DATE is order_day,
    origin is sales_channel
  aggregate:
    turnover is net_revenue,
    // ...
}
```

Save it in the Malloy folder (its imports are relative to that folder), for example with `jq -r .draft_malloy answer.json > models/daily_sales_draft.malloy`. The command itself writes no file.

`reconciliation.sql` is one read-only query that compares the report with the compiled draft, grouped by the report's keys (`SALES_DATE`, `origin`). Run it in your own warehouse. `reconciliation.expect` says how to read its one row of counts, and `reconciliation.notes` lists the differences that are expected.

## What the labels mean

| Label | Meaning |
| --- | --- |
| `proven` | The two definitions are equal: table, column, aggregate, filters and grain, with nothing left unread. A matching name never makes a column proven. |
| `likely` | They share their structure, but something differs or could not be read. `differences` says what. |
| `no_measure_yet` | No field of the model computes the column. `suggested_malloy` gives the definition when it can be written. A constant column is listed here too and needs no field. |

A ranked candidate can also be `name_only`: only its name supports it.

## The rest of the answer

| Field | Content |
| --- | --- |
| `problems` | What must not be missed: a draft that does not compile, or rows that are refuted. |
| `draft` | Whether the draft compiles, the compiled SQL (`runs`), missing, extra and mistyped columns, the grain compared with the report's, and `equivalence`: the result of the static proof attempt. |
| `reconciliation` | The comparison query. When it cannot be written, `sql` is `null` with the `reason`, the `missing_input` and the `command` to run. |
| `not_compared` (inside `reconciliation`) | Report columns the query leaves out, with the reason. |
| `next_steps` | What to do, in order. |
| `unread`, `warnings` | Parts of the project or the model that could not be read. |

## Limits

- `proven` is about definitions, not data. It rests on what Malloy assumes: a `primary_key` is unique, and dates are read in UTC.
- The static proof often answers `unknown`, for example over sums of floating-point numbers or a `UNION`. `unknown` is not a difference. Run the comparison query.
- A refuted proof is listed in `problems`, and `proven` labels are then lowered to `likely`.
- SQL's `SUM` gives `NULL` for a group with no values and Malloy's `sum` gives `0`. Such columns stay `proven` and the comparison query counts those groups as mismatched.
- No comparison query is written without a schema, when the draft groups by keys the report does not select, or when the report's grain cannot be read.
- Constant group keys (such as a `'sale'` column of a `UNION` branch) are left out of the compiled `GROUP BY`, which BigQuery requires.
- One Malloy folder is read per run.

## Local side effects

None. The command reads the project, the Malloy folder and the schema file, and prints one JSON document. It runs no query, writes no file and contacts no service. `executed` is always `false`.
