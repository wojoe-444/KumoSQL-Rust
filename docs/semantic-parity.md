# Semantic information parity

Use `kumosql parity` (or `semantic_parity::check_parity` in Rust, `kumosql.parity` in Python) to learn whether a candidate table can replace a legacy reporting table. The question is whether a BI tool reading the candidate can show the same information the legacy table shows, even if every calculated field has to be rewritten. Formally: does a derivation `V` exist with `V(candidate) = legacy`?

Give the SQL that builds each table from the same base tables. The check reads both queries offline, writes nothing and runs nothing.

```sh
kumosql parity \
  "SELECT region, SUM(CASE WHEN channel = 'WEB' THEN sales END) AS web_sales,
          SAFE_DIVIDE(SUM(margin), SUM(revenue)) AS margin_pct
   FROM orders WHERE status = 'DONE' GROUP BY region" \
  "SELECT region, channel, status, order_date, SUM(sales) AS sales,
          SUM(margin) AS margin, SUM(revenue) AS revenue
   FROM orders GROUP BY region, channel, status, order_date" \
  --no-prove --pretty
```

Every legacy column is reported as `direct`, `derived`, `broken` or `unknown`, with its `derivation` as SQL over candidate columns. In this example, `web_sales` becomes `SUM(CASE WHEN channel = 'WEB' THEN sales END)` and `margin_pct` becomes `SAFE_DIVIDE(SUM(margin), SUM(revenue))`. `derivation_sql` is the whole of `V`: `... FROM candidate WHERE status = 'DONE' GROUP BY region`.

## What a derivation may do

- Rename and cast candidate columns, and compute row-level expressions over them, such as one-hot flags from a categorical column.
- Filter candidate rows on candidate columns, to cut a broader row scope down to the legacy one. When the candidate is a stacked `UNION ALL` with a literal row-family column, `V` picks one branch by that column and reports it in `candidate_slice`.
- Roll a finer candidate grain up to the legacy grain. `SUM` and `COUNT` roll up as sums, `MIN` and `MAX` as themselves, and filtered measures such as `SUM(CASE WHEN dim = ... THEN x END)` as filtered sums of the candidate's parts. Ratios are recomputed from rolled-up parts, `AVG` from a sum and a count, and `COUNT(DISTINCT k)` only while `k` is still a candidate column.
- Read a non-additive candidate measure, such as a distinct count or a ratio, as it is when the candidate is already at the legacy grain.

## Breaks

A break names its `kind`, the legacy column when there is one, and a reason. Reasons name tables and columns only, never literals or data values.

| `kind` | Meaning |
| --- | --- |
| `lost_grain` | The candidate aggregated away a dimension the legacy table groups or filters by |
| `non_additive_measure` | A distinct count, average or ratio exists only at another grain, and its additive parts are missing |
| `row_scope_shrinkage` | The candidate drops rows the legacy table keeps: an inner join where the legacy query left-joins, a filter the legacy query does not apply, or a `HAVING` |
| `scope_mismatch` | The legacy row scope cannot be rebuilt from candidate columns |
| `formula_drift` | The inputs are in the candidate, but only inside formulas that do not reproduce the legacy one, such as a sum of ratios where the legacy table needs a ratio of sums |
| `no_source` | No candidate column carries the inputs |

Use `--column NAME` (repeatable, or comma-separated) when only some legacy columns matter. The others are listed in `ignored_columns` and cannot break parity. The legacy grain always counts.

## Verdict and live checks

`verdict` is `broken` when any break is found and `unknown` when a query uses a shape the check does not read. Unsupported shapes include window functions, `ROLLUP`, self-joins and `LIMIT`. Otherwise every compared column has a derivation built by exact rules. The check then asks the prover, within a short time limit, whether `V` over the inlined candidate SQL returns the legacy result. A proof makes the verdict `parity`. Otherwise it is `derivable`. Pass `--no-prove` to skip the proof.

`reconciliation_sql` is one read-only BigQuery `SELECT` that compares `V(candidate)` with the legacy table on live data. When the legacy grain columns are output columns, it joins on them and counts rows found on one side only, plus mismatches per column. `--tolerance` sets an absolute tolerance for measures. Otherwise it compares the two results as multisets of rows. Name the real tables with `--legacy-table` and `--candidate-table`. Running the SQL is up to you, in your own project.

`assumptions` lists what a derivation rests on beyond its rules. For example, a candidate that left-joins a table the legacy query does not read holds only if that table has one row per join key. Declare such keys with `--unique-keys '{"customers": [["id"]]}'`. `--schema` gives base-table columns, to place unqualified columns in joins and to expand `SELECT *`.

The derivation and reconciliation SQL are query text and contain the literals of both queries. The rest of the report does not.
