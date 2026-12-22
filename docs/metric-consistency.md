# Metric consistency

Two output columns can carry the same name and different meanings: one counts refunds that were not fraud, the other counts all of them; one is computed over only the last 90 days; one joins a table that can repeat its rows. And one metric can be written in three models under three names (`refund_rate`, `pct_refunded`, `refund_pct`), each a little different. KumoSQL reads the SQL, states what each output column is in one canonical form, finds the columns that are probably the same metric, and explains how their definitions differ. It reports what it read. It does not judge which definition is right, or whether a difference matters to you.

## Overview

The feature is a pipeline of five steps. Each step is a command and a library function of its own, and each feeds the next:

| Step | Command | Result |
| --- | --- | --- |
| 1. [Definition](#metric-definitions) | `kumosql metric-definition` | What one output column computes: aggregate, measure, condition, ratio, scale, row scope, grain, null handling. BI calculated fields are definitions too ([BI calculated fields](#bi-calculated-fields)). |
| 2. [Candidates](#candidate-discovery) | `kumosql metric-candidates` | Clusters of columns that are **probably** the same metric, from names, descriptions, definitions and readers. |
| 3. [Diff](#logic-diff) | `kumosql metric-diff` | The typed differences between two definitions, each with a severity, the fragment on both sides (file and line) and one sentence. |
| 4. [Proof](#prove-counterexample-and-gap-sql) | `kumosql metric-proof` | For two columns: proven `equivalent` under listed facts, `different` with source rows that show it, or `unknown`. Plus read-only SQL that sizes the gap. |
| 5. [Report](#report-acknowledgements-and-ci) | `kumosql metrics consistency` | The clusters ranked, a suggested canonical member, the diff of every other member against it, acknowledgements of intended differences, and a CI gate. |

**What is and is not a proof.** Only step 4 proves anything, and only about the two metric queries under the facts the project declares (the result lists them). Everything else describes what was written:

- A *candidate* is a guess from names, descriptions and shared sources. It never says two columns are equal.
- *Equal definitions* (`equal_definitions`, `semantic_eq`, a pair `identical`) mean the two columns are written in forms of one meaning, such as `COUNTIF(p)`, `SUM(IF(p, 1, 0))` and `COUNT(CASE WHEN p THEN 1 END)`. This is not a proof that the values are equal, and the prover has no rule that relates those forms: `metric-proof` answers `unknown` for them, never `equivalent`.
- A *difference* is a difference between two written definitions. It is not proof that the values differ in your data; `metric-proof` and its gap SQL are the way to find out.
- Whatever cannot be read or decided is reported `unresolved` or `unknown` with a reason. It is never dropped, and never reported as equal.

**Offline and read-only.** Everything runs on your machine. KumoSQL contacts no service, and nothing about your project, your SQL or your data goes anywhere: there is no network call, no telemetry and no central service. **No SQL is executed.** The SQL that `metric-proof` writes (gap SQL, one query per difference) is checked to be read-only, printed, and left for you to read and, if you choose, run in your own project. The only command of the group that writes a file is `metrics acknowledge`, which adds a dated entry to the crosswalk in your data folder.

## Worked example

The fixture `crates/kumosql-cli/tests/fixtures/metric_end_to_end` is a small Dataform project (all names invented) with two raw tables, `raw.orders` and `raw.customers`, and one metric, the refund rate, computed in three models that have drifted. Two unrelated metrics sit next to them.

```text
definitions/
  orders.sqlx, customers.sqlx    declarations of raw.orders and raw.customers
  stg_customers.sqlx             core.stg_customers (unique key: customer_id)
  stg_orders.sqlx                core.stg_orders: orders of real customers
  finance_refunds.sqlx           column refund_rate
  ops_refunds.sqlx               column pct_refunded
  marketing_refunds.sqlx         column refund_pct
  order_volume.sqlx              column order_count        (unrelated)
  customer_signups.sqlx          column signup_count       (unrelated)
```

The three models, abridged (the `config` blocks carry the column descriptions, for example `refund_rate: "Share of orders that were refunded, by region"`):

```sql
-- finance_refunds.sqlx: counts distinct orders
SELECT region,
  SAFE_DIVIDE(
    COUNT(DISTINCT IF(status = 'refunded', order_id, NULL)),
    COUNT(DISTINCT order_id)) AS refund_rate
FROM ${ref("orders")} GROUP BY region

-- ops_refunds.sqlx: counts rows, and reads stg_orders, which drops test accounts
--   (stg_orders joins stg_customers and has WHERE NOT c.is_test)
SELECT region,
  SAFE_DIVIDE(COUNTIF(status = 'refunded'), COUNT(*)) AS pct_refunded
FROM ${ref("stg_orders")} GROUP BY region

-- marketing_refunds.sqlx: counts rows, multiplied by 100
SELECT region,
  100 * SAFE_DIVIDE(COUNTIF(status = 'refunded'), COUNT(*)) AS refund_pct
FROM ${ref("orders")} GROUP BY region
```

### The report

```text
kumosql metrics consistency project --schema schema.json --format markdown
```

```text
## Metric consistency

1 cluster(s) of probably-equal metrics; 1 divergent, 6 open difference(s), 0 acknowledged, 0 stale acknowledgement(s).

### 1. `finance_refunds.refund_rate` (`mc-e7da77fe9f70`, divergent)

Rank score **2.2437** = reach 1 (0 model reader(s) + 0 external consumer(s) + 1) x severity high (weight 3; 6 high, 0 medium, 0 low open) x confidence 0.7479 (meaning-backed).

Suggested canonical: `finance_refunds.refund_rate` - tied with 0 reader(s) and the same assertions; the smallest id.

| Member | Readers | Assertions | Against canonical |
|---|---|---|---|
| `finance_refunds.refund_rate` | 0 | no | canonical |
| `marketing_refunds.refund_pct` | 0 | no | divergent |
| `ops_refunds.pct_refunded` | 0 | no | divergent |

- `marketing_refunds.refund_pct` (divergent): **ratio_numerator** (high) - The numerators differ: A aggregates distinct values ('COUNT(DISTINCT orders.order_id)') while B aggregates every row ('COUNT(*)'), so repeated values count once in A only.
- `marketing_refunds.refund_pct` (divergent): **ratio_denominator** (high) - The denominators differ: A aggregates distinct values ('COUNT(DISTINCT orders.order_id)') while B aggregates every row ('COUNT(*)'), so repeated values count once in A only.
- `marketing_refunds.refund_pct` (divergent): **scale** (high) - A multiplies the value by 1; B multiplies it by 100 (a percentage against a fraction, or another unit).
- `ops_refunds.pct_refunded` (divergent): **row_scope_missing** (high) - B excludes rows unless 'EXISTS_MATCH(customers.customer_id = orders.customer_id)' (an inner join of 'stg_orders'); A does not.
- `ops_refunds.pct_refunded` (divergent): **ratio_numerator** (high) - The numerators differ: A aggregates distinct values ('COUNT(DISTINCT orders.order_id)') while B aggregates every row ('COUNT(*)'), so repeated values count once in A only.
- `ops_refunds.pct_refunded` (divergent): **ratio_denominator** (high) - The denominators differ: A aggregates distinct values ('COUNT(DISTINCT orders.order_id)') while B aggregates every row ('COUNT(*)'), so repeated values count once in A only.

The full report is the `kumosql/metric-consistency/v1` JSON document: run `kumosql metrics consistency --format json`.
```

The report finds **one cluster with three members**. `order_count` and `signup_count` are metrics too, but their names, descriptions and definitions are too different from the refund rates to score as candidates, so they join nothing. With nobody reading any member, no tie is broken by readers or assertions, so the canonical member is the smallest id, `finance_refunds.refund_rate`; the other two are diffed against it. The report lists the top-level kind of each difference. The two ratio parts hide a `distinct_vs_rows` difference, which the diff below names.

The same report as JSON (`kumosql/metric-consistency/v1`, `--format json`; abridged to the cluster, its ranking and the first pair):

```json
{
  "schema": "kumosql/metric-consistency/v1",
  "summary": { "clusters_total": 1, "divergent_clusters": 1, "open_divergences": 6, "acknowledged_divergences": 0 },
  "clusters": [
    {
      "id": "mc-e7da77fe9f70",
      "rank": 1,
      "status": "divergent",
      "ranking": {
        "reach": { "value": 1, "model_readers": 0, "external_consumers": 0 },
        "severity": { "aggregate": "max", "level": "high", "weight": 3, "high": 6, "medium": 0, "low": 0 },
        "confidence": { "score": 0.7479, "label": "meaning_backed" },
        "score": 2.2437
      },
      "canonical": {
        "id": { "kind": "column", "model": "proj.core.finance_refunds", "column": "refund_rate" },
        "rule": "id_order",
        "reason": "tied with 0 reader(s) and the same assertions; the smallest id"
      },
      "members": [ "... finance_refunds.refund_rate, marketing_refunds.refund_pct, ops_refunds.pct_refunded ..." ],
      "pairs": [
        {
          "canonical": { "kind": "column", "model": "proj.core.finance_refunds", "column": "refund_rate" },
          "member": { "kind": "column", "model": "proj.core.marketing_refunds", "column": "refund_pct" },
          "candidate_score": 0.6718,
          "status": "divergent",
          "divergences": [
            { "difference": "ratio_numerator", "severity": "high" },
            { "difference": "ratio_denominator", "severity": "high" },
            { "difference": "scale", "severity": "high" }
          ],
          "diff": { "...": "the metric-diff document of the pair" }
        },
        { "member": { "model": "proj.core.ops_refunds", "column": "pct_refunded" }, "status": "divergent", "...": "..." }
      ]
    }
  ]
}
```

### The three differences

`diff` in each pair is the `metric-diff` document. For the finance and ops columns:

```text
kumosql metric-diff project --schema schema.json --left finance_refunds.refund_rate --right ops_refunds.pct_refunded --format markdown
```

| Kind | Severity | A | B | Explanation |
| --- | --- | --- | --- | --- |
| row_scope_missing | high | - | `EXISTS_MATCH(customers.customer_id = orders.customer_id)` (definitions/stg_orders.sqlx:13) in `stg_orders` | B excludes rows unless `EXISTS_MATCH(customers.customer_id = orders.customer_id)` (an inner join of `stg_orders`); A does not. |
| row_scope_missing | high | - | `NOT (customers.is_test)` (definitions/stg_orders.sqlx:14) in `stg_orders` | B excludes rows unless `NOT (customers.is_test)` (WHERE of `stg_orders`); A does not. |
| ratio_numerator | high | `COUNT(DISTINCT orders.order_id) FILTER (WHERE orders.status = 'refunded')` (definitions/finance_refunds.sqlx:12) in `finance_refunds` | `COUNT(*) FILTER (WHERE orders.status = 'refunded')` (definitions/ops_refunds.sqlx:11) in `ops_refunds` | The numerators differ: A aggregates distinct values (`COUNT(DISTINCT orders.order_id)`) while B aggregates every row (`COUNT(*)`), so repeated values count once in A only. |
| numerator > distinct_vs_rows | high | `COUNT(DISTINCT orders.order_id)` (definitions/finance_refunds.sqlx:12) in `finance_refunds` | `COUNT(*)` (definitions/ops_refunds.sqlx:11) in `ops_refunds` | A aggregates distinct values (`COUNT(DISTINCT orders.order_id)`) while B aggregates every row (`COUNT(*)`), so repeated values count once in A only. |
| ratio_denominator | high | `COUNT(DISTINCT orders.order_id)` (definitions/finance_refunds.sqlx:13) in `finance_refunds` | `COUNT(*)` (definitions/ops_refunds.sqlx:11) in `ops_refunds` | The denominators differ: A aggregates distinct values (`COUNT(DISTINCT orders.order_id)`) while B aggregates every row (`COUNT(*)`), so repeated values count once in A only. |
| denominator > distinct_vs_rows | high | `COUNT(DISTINCT orders.order_id)` (definitions/finance_refunds.sqlx:13) in `finance_refunds` | `COUNT(*)` (definitions/ops_refunds.sqlx:11) in `ops_refunds` | A aggregates distinct values (`COUNT(DISTINCT orders.order_id)`) while B aggregates every row (`COUNT(*)`), so repeated values count once in A only. |

- **Distinct against rows** (`distinct_vs_rows`): finance counts distinct orders, ops counts rows. The difference sits inside the ratio's numerator and denominator, so the diff lists it nested under `ratio_numerator` and `ratio_denominator` (`numerator > distinct_vs_rows`). The finance model's numerator is also conditional (`FILTER (WHERE status = 'refunded')`), and both sides have the same condition, so it is not reported as a difference.
- **An extra filter** (`row_scope_missing`): ops reads `stg_orders`, which keeps only orders of customers that exist in `stg_customers` and are not test accounts. Both conditions are reported with the model that wrote them (`stg_orders`) and the file and line, although the SQL that reads them is in `ops_refunds`. Swapping A and B turns `row_scope_missing` into `row_scope_extra`.
- **A scale** (`scale`): the marketing column multiplies by 100.

The pair of the marketing column has the same two `distinct_vs_rows` differences and, in place of the filters, the scale:

| Kind | Severity | A | B | Explanation |
| --- | --- | --- | --- | --- |
| scale | high | `multiplier 1` (definitions/finance_refunds.sqlx:11) in `finance_refunds` | `multiplier 100` (definitions/marketing_refunds.sqlx:11) in `marketing_refunds` | A multiplies the value by 1; B multiplies it by 100 (a percentage against a fraction, or another unit). |

### Proving or sizing the gap

```text
kumosql metric-proof project --schema schema.json --left finance_refunds.refund_rate --right ops_refunds.pct_refunded
```

The document says `verdict.status` is `different`: `"on 1 source row(s) the two metrics return different values"`, and carries the source rows (`counterexample`), the SQL that sizes the gap on your real tables (`gap_sql`) and one query per difference that can be turned off alone (`attribution`). The SQL is printed and is not run. See [Prove, counterexample and gap SQL](#prove-counterexample-and-gap-sql).

### Keeping it fixed: the CI gate

```text
kumosql metrics consistency project --schema schema.json --format json > baseline.json   # on the main branch
kumosql metrics consistency project --schema schema.json --baseline baseline.json --fail-on new-metric-divergence
```

A project where the three models are written in the same form is no problem for the gate. Rewrite them as `COUNTIF(status = 'refunded')`, `SUM(IF(status = 'refunded', 1, 0))` and `COUNT(CASE WHEN status = 'refunded' THEN 1 END)`, each over `COUNT(*)` of the same table, and the report still finds the cluster of three, with `status` `consistent`, no `divergences`, every pair `identical`, and exit status 0 with the same `--fail-on`. The drifted project against a baseline without the cluster exits with status 3 and the stderr line `kumosql: gate new-metric-divergence failed: 6 new metric divergence(s) not in the baseline`. An intended difference, such as the percentage in `refund_pct`, is recorded with `kumosql metrics acknowledge` and stops failing the gate; see [Acknowledging a known difference](#acknowledging-a-known-difference).

The tests `crates/kumosql-analysis/tests/integration/metric_consistency.rs` (module `end_to_end`) and `crates/kumosql-cli/tests/metric_end_to_end.rs` run exactly this project.

## Metric definitions

```
kumosql metric-definition <project-dir> [--model MODEL [--column COLUMN [--branches]]] [--assume-grain ...] [--schema FILE]
```

```rust
use kumosql_analysis::metrics::{metric_definition, MetricDefinitionOptions};

let def = metric_definition(&pipeline, "daily_refund_rate", "refund_rate_pct", &MetricDefinitionOptions::default());
```

The CLI prints `kumosql/metric-definition/v1` JSON (schema: `crates/kumosql-api/schemas/v1/metric-definition.schema.json`, also printed by `kumosql schema metric-definition`). The library exposes `metric_definition`, `model_metric_definitions` and `metric_definitions`; the last returns every column of every model sorted by model and column, independent of the order the models were loaded in. In Python, `kumosql.metric_definition(project_dir, model=None, column=None)`.

A column of a `UNION` has one definition per branch: `--model MODEL --column COLUMN --branches` lists them in `branches`, and `union_branch_metric_definitions(&pipeline, model, column, &options)` returns them in Rust. This works whether the branches are matched by position or `BY NAME`, and whether the union is the model's whole query or a CTE, subquery or upstream model whose column is selected as is (or under rounding, a constant scale or a `COALESCE` default). A branch that lacks the column (`FULL` or `LEFT ... BY NAME`) has the measure `NULL`. As for any definition, the filters of every `SELECT` over the union apply to each branch, whether it names the column or passes it through with `SELECT *`. Any other column gives just its one definition.

### What a definition holds

| Field | Meaning |
| --- | --- |
| `aggregate` | `sum`, `count`, `avg`, `min`, `max`, `any_value`, ... with a `distinct` flag. `{"other": "NAME"}` for a function not listed. `null` when the column is not aggregated here. |
| `measure` | What is aggregated, as normalized meaning text over source columns (`col:proj.raw.orders.amount`), or `*` for rows. Includes the source columns it reads. |
| `conditional` | The predicate inside the aggregate. `COUNTIF(p)`, `COUNT(IF(p, 1, NULL))`, `SUM(IF(p, 1, 0))`, `SUM(CASE WHEN p THEN 1 ELSE 0 END)` and `COUNT(CASE WHEN p THEN 1 END)` are one definition: a `count` of `*` conditional on `p`. |
| `ratio` | When the column is a division: the numerator and denominator, each a complete definition, and what happens when the denominator is zero (`error`, `null`, `zero`, `ieee_special`). `SAFE_DIVIDE(a, b)`, `a / NULLIF(b, 0)` and `IF(b = 0, NULL, a / b)` agree. |
| `scale` | `value = rounding(multiplier * core + offset)`, with exact rational constants as text (`"100"`, `"1/1000"`). `100 * a / b` and `a / b * 100` have the same scale. |
| `row_scope` | The conditions on the rows that reach the aggregate: `WHERE`, one-sided join `ON` conditions, the existence condition of inner joins, `HAVING` and `QUALIFY`, collected through upstream models and CTEs. In conjunctive normal form, sorted and without duplicates, written over source columns, so `status != 'x'` in a staging view and in the final query agree. Each entry names the model that wrote it and where. |
| `time_window` | The conjuncts of the row scope that constrain a `DATE`, `TIMESTAMP` or `DATETIME` column (by schema type, or by a clock or date constructor), split out so windows can be compared on their own. |
| `grain` | `table` (scalar aggregate), `{"keys": [...]}` (the `GROUP BY` keys or the model grain, as source meanings) or `{"unknown": reason}`. |
| `fanout_risk` | Joins whose other side has no proven unique key on the join columns, so the join can repeat rows before the aggregate. A key the project declares counts as proven. The reason is one of `no_proven_unique_key`, `join_columns_do_not_cover_key`, `join_can_multiply_rows`, `not_a_plain_join`. |
| `null_handling` | `COALESCE` inside the aggregate (`measure_default`) or around it (`result_default`); what the aggregate yields for a group with rows but none that match (`no_match_result`: `SUM(IF(p, x, 0))` is `zero`, `SUM(IF(p, x, NULL))` is `null`); and, at `table` grain only, what it yields over no rows (`empty_input_result`: `COUNT` is `zero`, `SUM` is `null`). |
| `passthrough_of` | For `SELECT x` copies of an upstream column, the column copied. A copy takes the upstream column's definition, so a renamed column compares equal to its source. |
| `location` | Project-relative file and 1-based line of the `SELECT` item, and of each predicate, measure and fan-out join. `null` when the text cannot be located unambiguously. |
| `unresolved` | Every part that could not be read, with a reason. |

### Comparing

`MetricDefinition` derives `PartialEq`. `without_locations()` clears source locations (in ratio sides too) so definitions of the same text in different files compare with `==`. `semantic_view()` also drops model and column names, `origin_model`, `passthrough_of` and the order of the row scope. `semantic_eq(&other)` compares semantic views and is `false` when either definition has anything unresolved or an unknown grain: what could not be read is never reported equal.

Differences the definition keeps apart on purpose: a `SUM` over a filtered scope and the same `SUM` with the filter inside an `IF` (different `row_scope`, different `grain` effects); `COUNT(x)` and `COUNT(*)`; `SUM(IF(p, 1, 0))` and `COUNTIF(p)` over an empty input at table grain; `SUM(CAST(p AS INT64))`, which is `NULL` for an all-`NULL` group and is therefore not folded into a count.

### Limits

- Sides of a ratio carry the row scope, grain and fan-out of the `SELECT` that computes them; an inline side repeats the ratio's own, and a side read from a CTE or model carries that source's.
- A `SUM` of an upstream `SUM` is not flattened: the outer aggregate is reported over the upstream column.
- `RIGHT` and `FULL` joins, window functions in measures, and expressions that cannot be normalized are listed in `unresolved` with a reason, not guessed.
- Row-scope predicates are normalized syntactically (case, quoting, operand order of comparisons, De Morgan, `BETWEEN`, absorption, at most 64 clauses). Two predicates that are equal only by arithmetic or data facts are reported as different, never as equal.
- A filter on `CURRENT_DATE()` or `CURRENT_TIMESTAMP()` is read as written. Its value is not evaluated.

## Candidate discovery

```
kumosql metric-candidates <project-dir> [--select GLOB]... [--tag TAG]... [--folder DIR]...
    [--candidate-threshold SCORE] [--split-threshold SCORE] [--abbreviation WORD=EXPANSION]...
    [--compare-within-model] [--assume-grain ...] [--schema FILE]
```

```rust
use kumosql_analysis::metrics::{metric_candidates, MetricCandidateOptions};

let found = metric_candidates(&pipeline, &MetricCandidateOptions::default());
for cluster in &found.clusters {
    println!("{} {:?} {:?}", cluster.id, cluster.label, cluster.members);
}
```

A person finds columns that are trying to be the same metric by scanning names and descriptions. `metric-candidates` does that scan and shows its work. It says **probably the same metric** and nothing more: a candidate is not a claim that two columns have equal values or equal definitions. Compare the definitions (`semantic_eq`) for that.

The CLI prints `kumosql/metric-candidates/v1` JSON (schema: `crates/kumosql-api/schemas/v1/metric-candidates.schema.json`, also printed by `kumosql schema metric-candidates`). In Python, `kumosql.metric_candidates(project_dir, ...)`.

### What is compared

Every output column that is aggregated or divided is a metric. Row-level columns (`status`, `order_id`) are not; they are counted in `stats.not_metrics`. `--select` (model key, `schema.name` or name globs with `*` and `?`), `--tag` and `--folder` narrow the models: every kind given must match, any entry of a kind will do. Two columns of the same model are not compared unless `--compare-within-model` is given.

A column that is a plain copy of an upstream column (`passthrough_of`, followed through chains of copies) is the same metric as its origin, not a competing one. Copies are never compared. They are listed in `excluded_passthroughs` with the origin they copy (`origin_compared` says whether the origin was among the compared metrics), and the models that read a copy count as readers of the origin.

### The signals

A pair's score is the sum of four contributions, each its raw score (0 to 1) times a weight. The defaults add to 1.

| Signal | Weight | Raw score | Evidence reported |
| --- | --- | --- | --- |
| `name` | 0.40 | Weighted word overlap (below) | the words of each name, the words both have, whether both carry a unit-family word, whether the names say different kinds of number |
| `description` | 0.15 | Overlap of the content words of the `columns:` descriptions (and docs): shared weight divided by the weight of the shorter description; 0 below two shared words | the words matched; whether both have a description |
| `meaning` | 0.35 | From the metric definitions (below) | shared source columns and tables, aggregate family of each, shared numerator and denominator sources |
| `consumers` | 0.10 | Jaccard overlap of the readers | the shared readers and the count of each side |

**Name.** A name is split at `_`, `-`, spaces, case changes and letter/digit changes, lower-cased, and its abbreviations are expanded (`cnt` to `count`, `amt` to `amount`, `pct` to `percent`, `qty` to `quantity`, `num` to `number`, `avg` to `average`, `cust` to `customer`). Each word is stemmed by a small deterministic stemmer without a dictionary: plurals (`ies`, `es` after `s x z ch sh`, a trailing `s`), `ed` and `ing`, and a doubled final consonant are removed, so `refunds`, `refunded` and `refunding` are `refund`. `percent`, `percentage`, `rate` and `ratio` are one unit family. Word order does not matter, so `refund_rate`, `pct_refunded` and `refund_pct` are the same name. The score is the weight of the shared words over the weight of all words. Words that only say what kind of number it is (`count`, `total`, `amount`, `number`, `sum`, `average`, `ratio`, `value`, `quantity`, and period words such as `daily`) weigh 0.2 and every other word 1, so `order_count` and `session_count` do not match on `count`. When both names say a kind of number (a ratio, a count, an amount, an average) and the kinds do not overlap, the score is halved: `refund_rate` and `refund_count` are not one metric.

**Meaning.** From the `MetricDefinition`: the source columns read by the aggregate and its condition, the tables read anywhere in the definition, the aggregate family (`ratio`, `count`, `sum`, `average`, `extreme`, ...), and for two ratios the numerator and denominator sources, each side compared on its own (a side that counts rows is `*`, shared only next to a shared table). The score is `0.75 * overlap + 0.25 * same_family`, where the overlap is the Jaccard overlap of the source columns (the mean of the two sides' overlaps for ratios). With no shared source column, the overlap is 0.4 times the Jaccard overlap of the tables. With no overlap at all the score is 0: the same aggregate family alone is not evidence.

**Consumers.** The models whose queries read the column anywhere (select, filter, join, grouping), other than its own model. Readers of a pass-through copy count for its origin. Other kinds of consumer (dashboards, workbooks) enter through `MetricCandidateInput.consumers`.

### Labels and ranking

A pair is a candidate when its score is at least `pair_threshold` (default 0.40). It is `meaning_backed` when the description, meaning or consumers signal has a raw score of at least 0.15, and `name_only` otherwise. A name-only match is allowed but ranked below every meaning-backed match: clusters and pairs sort by label first, then score (best first), then id. A cluster is `meaning_backed` when any of its pairs is.

### Clusters

1. Connected components of the candidate pairs.
2. A component of two metrics is a cluster. A component of three or more is split at its weak links: the pairs below `split_threshold` (default 0.50) are removed, and each connected group of two or more that remains is a cluster. A metric left alone is not clustered; the pairs it had are listed in `weak_pairs`, so nothing disappears.
3. A cluster larger than `max_cluster_size` (25) is split again the same way at the next higher score among its pairs. One that cannot be split is marked `oversized`.

A cluster lists its members (sorted), every candidate pair between them and the mean pair score. Its `id` is `mc-` and the first 12 hex digits of the SHA-256 of the sorted member keys. Names alone reach 0.40 at most, so with the defaults two names that are one name after normalization are a candidate pair at the 0.40 floor, yet fall below the 0.50 split threshold and require at least one confirming signal (`meaning`, `description`, or `consumers`) to survive splitting inside a multi-member group.

### Scale

Metrics are compared only inside blocks: those that share a name word that is not generic, the same set of name words, or a source table. `stats.compared_pairs` counts the pairs scored and stays far below all pairs. A block of more than `max_block_size` metrics (400) is not compared pairwise; it is listed in `stats.oversized_blocks`, and its members are still compared through any other block they share.

### Settings and the config file

`pair_threshold`, `split_threshold`, the abbreviation list, signal weights, `max_cluster_size`, `max_block_size` and the selection are fields of `MetricCandidateOptions`. Abbreviations are merged over the built-in list; an entry for a built-in word replaces it. The CLI reads three of them from the `metrics` section of [`kumosql.yaml`](config.md):

```yaml
metrics:
  abbreviations: { rev: revenue, sess: session }
  candidate_threshold: 0.45
  split_threshold: 0.6
```

A flag beats the file and the file beats the default. `--abbreviation` replaces the file's whole list. Unless it is set, the split threshold follows a raised candidate threshold. The output's `settings` member shows what the run used.

### Metrics that are not warehouse columns

`cluster_metrics(&[MetricCandidateInput], &options)` takes metrics from anywhere. A `MetricId` is a warehouse column (`{"kind": "column", "model", "column"}`) or a field of another asset (`{"kind": "external", "asset", "container", "field"}`), and the input carries its name or caption, description, a `MetricDefinition` (only the known parts need to be filled in) and its consumers. The result does not depend on the order of the inputs.

### Limits

- Names and descriptions are evidence of intent, not of meaning. Two columns that share a name and differ in definition are still candidates; two that are the same metric under unrelated names are found only through their definitions, descriptions and readers.
- The stemmer does not know irregular forms (`cancelled` and `canceled` are different words).
- A metric that counts rows (`COUNT(*)`) has no source column; it is matched through its condition, grain and row scope, and through the table.
- A metric with unresolved parts is still compared on what was read; read its `unresolved` list before trusting a match.
## BI calculated fields

A Tableau workbook's calculated field can disagree with the warehouse column it shadows ("Refund Rate" dividing by gross value where the model divides by net value), and two workbooks can define one caption two ways. `kumosql metric-candidates --assets <file or folder>` (repeatable) reads the calculated fields of `.twb` and `.twbx` workbooks, writes each as a metric definition, and compares them with the warehouse columns and with each other. In the library, `kumosql_assets::bi_metrics::bi_metrics` does the reading and `kumosql_analysis::metrics::{metric_candidate_inputs, cluster_metrics, diff_metrics}` the comparing. `kumosql_api::metric_candidates` takes `MetricCandidateParams::assets` and joins them.

Everything is read from the files you name. No client is created and nothing is contacted: the workbook is parsed locally, and the temporary models the definitions are derived from exist only in memory (the SQL written for them is checked with `validate_readonly_query` and never run). Symbolic links in a folder are not followed. Notebooks are not read: a Jupyter notebook carries no named metric formulas, only code.

### How a field becomes a definition

The formula is read and written as the BigQuery expression with the same meaning, then derived exactly like a model's `SELECT` item, so the same normal forms apply and `COUNTIF(p)` and `SUM(IIF(p, 1, 0))` are one definition.

| Tableau | Read as |
| --- | --- |
| `SUM`, `AVG`, `MIN`, `MAX`, `COUNT` | the same aggregate |
| `COUNTD(x)` | `Count` with `distinct` |
| `MEDIAN(x)` (the whole formula) | `Other("MEDIAN")` |
| `ATTR(x)` | `ANY_VALUE`, with an `unresolved` note: `ATTR` yields `*` when values differ |
| `IF c THEN x END`, `IIF(c, x, NULL)`, `CASE WHEN c THEN x END` inside an aggregate | `conditional`; no match gives `NULL` |
| `SUM(IIF(c, 1, 0))`, `SUM(IF c THEN 1 ELSE 0 END)` | a count with `conditional`; no match gives `0` |
| `a / b` | a ratio whose `zero_denominator` is `null`: Tableau's `/` returns `NULL` for a zero denominator, like `SAFE_DIVIDE`. A model's plain `a / b` is `error`, so the two differ in `zero_denominator`. |
| `* 100`, `ROUND(x, n)` | `scale` (multiplier, rounding) |
| `ZN(x)`, `IFNULL(x, 0)` | `COALESCE(x, 0)`: `measure_default` inside an aggregate, `result_default` around it |

A calculated field a formula references is inlined. A field that is a row-level value (no aggregate, no ratio) is read but is not a metric: it is listed in `bi_fields` and not compared. A dimension that cannot be read and does not look like a metric (a `YEAR([date])`) is counted in the asset's `not_metrics` and nothing else.

### Resolving fields to warehouse columns

A field reference goes through the data source's own mapping (its `<cols>` and metadata) to a column of a relation, and the relation to a table. The column reads as `col:<project>.<dataset>.<table>.<column>`, the meaning text of warehouse definitions, so the two sides compare. Further:

- A data source that reads a table which is a **model** of the project resolves the column through the model: a pass-through column reads as the column it copies; a row-level expression reads as its own meaning.
- A column that is itself an **aggregate or a ratio** of the model stays a reference, `col:<model key>.<column>`, with an `unresolved` entry (`part: "column"`) that the re-aggregation was not composed. It is never guessed.
- A column of a **custom SQL** relation is `col:bi_custom_sql.<workbook and data source>.<relation>.<column>`, with an `unresolved` entry: it is not resolved to a warehouse column.
- A field that reads columns of **more than one relation** of a data source is read with an `unresolved` entry (`part: "fanout"`): row repetition by the data source's join is not evaluated.
- **Data-source filters** (inclusive member lists on a column) become the `row_scope`, with origin `data_source_filter`. A filter of any other shape (a range, an exclusion, a relative date, a filter on a calculation) is an `unresolved` entry (`part: "row_scope"`). Filters of a sheet are not read: they differ per sheet.

A field is computed at the level of detail of each view that uses it, which the workbook field does not state, so its grain is `unknown` (`viz_level_of_detail`). Against a warehouse column the diff therefore carries one `unresolved` difference for the grain, and `equal_definitions` is never true for a BI field. Every other difference is real: the negative case `SUM(IIF([status] = "refunded", 1, 0))` against `COUNTIF(status = 'refunded')` shows the grain and nothing else.

### What stays unread

A formula the reader does not know is never dropped. It is emitted with an `unresolved` entry (`part: "formula"`) and a reason, and is also listed in the document's `unparsed` member. Reasons are `level_of_detail_expression` (`{FIXED ...}`), `table_calculation: NAME` (`RUNNING_SUM`, `WINDOW_AVG`, `LOOKUP`, ...), `parameter_reference`, `cross_data_source_reference` (a blended field), `unknown_function: NAME`, `reference_to_unknown_field: [name]`, `calculated_field_cycle`, `field_without_data_source_column: [name]`, `syntax_error: ...` and a few more. The columns the formula reads are kept in `measure.sources`, so an unread field still shares source columns with the metrics it resembles.

### Identity, signals and the diff

A field is `{"kind": "external", "asset": <workbook path, project-relative when inside the project>, "container": <data source caption>, "field": <internal name>}`. The caption is its name and the field's description is its description, both signals of candidate discovery. The sheets and dashboards that use the field are its consumers, and a warehouse model column that a workbook's data source reads gains that workbook as a consumer. Two fields of one data source are not compared unless `--compare-within-model` is set.

The document gains four members when `--assets` is given: `assets` (each file read, or why it could not be), `bi_fields` (every calculated field with its definition, caption, formula, line, sheets and dashboards), `unparsed`, and `differences`: the `metric-diff` comparison of every cluster pair that has a workbook field in it, with the asset path, data source, sheet and field on the workbook side. Without `--assets` none of them is present. `--select`, `--tag` and `--folder` narrow the models only.

## Logic diff

```
kumosql metric-diff <project-dir> --left MODEL.COLUMN --right MODEL.COLUMN [--format json|markdown] [--assume-grain ...] [--schema FILE]
                    [--not-null COLUMN]... [--integer COLUMN]... [--exact COLUMN]...
```

```rust
use kumosql_analysis::metrics::{diff_metrics, metric_definition, render_markdown, MetricDefinitionOptions};

let options = MetricDefinitionOptions::default();
let a = metric_definition(&pipeline, "revenue_a", "revenue", &options);
let b = metric_definition(&pipeline, "revenue_b", "revenue", &options);
let diff = diff_metrics(&a, &b);          // or diff_metrics_with(&a, &b, &MetricDiffOptions { .. })
println!("{}", render_markdown(&diff));
```

Two definitions that are not equal still need explaining: which part differs, in the terms an analyst uses when reviewing two metrics side by side. `diff_metrics` compares two definitions part by part and lists typed differences, each with a severity, the fragment on both sides (with file and line), and one sentence. The CLI prints the `kumosql/metric-diff/v1` JSON document (schema: `crates/kumosql-api/schemas/v1/metric-diff.schema.json`, also printed by `kumosql schema metric-diff`) or, with `--format markdown`, a table for pull requests and reports. In Python, `kumosql.metric_diff(project_dir, left=..., right=...)` returns the JSON document.

```
| Kind | Severity | A | B | Explanation |
| --- | --- | --- | --- | --- |
| aggregate_function | high | `SUM(orders.amount)` (definitions/revenue_a.sqlx:8) in `revenue_a` | `AVG(orders.amount)` (definitions/revenue_b.sqlx:8) in `revenue_b` | A aggregates with `SUM`; B aggregates with `AVG`. |
| row_scope_missing | high | - | `orders.status != 'cancelled'` (definitions/revenue_b.sqlx:10) in `revenue_b` | B excludes rows unless `orders.status != 'cancelled'` (WHERE of `revenue_b`); A does not. |
| row_scope_conflict (subset) | high | `orders.status IN ('a', 'b')` (definitions/rate_a.sqlx:9) in `rate_a` | `orders.status != 'c'` (definitions/rate_b.sqlx:8) in `rate_b` | A keeps only rows where `orders.status IN ('a', 'b')` (WHERE of `rate_a`) but B has `orders.status != 'c'` (WHERE of `rate_b`); every row A keeps, B keeps too (A is stricter). |
```

### What the diff says

Two row conditions can keep the same rows only because of what a source column holds: `qty > 0` and `qty >= 1` agree when `qty` is a whole number, and `qty IS NOT NULL` keeps every row when `qty` is never `NULL`. The diff assumes nothing about your data, so it reports these. Say what you know with `--integer`, `--not-null` or `--exact` (an exact numeric type), each naming a source column as `project.schema.table.column`, the way `metric-definition` prints it. A name that matches no column has no effect.

`equal_definitions` is **definitional** equality: no difference, and nothing unresolved on either side. It is not a proof that the two columns hold equal values. The data, the contents of upstream tables, and anything outside the definition are not compared. A definition with an unresolved part is never equal to anything, and an unresolved part is a difference of its own (`unresolved`, with its reason), never skipped.

The diff is minimal. A condition both sides require is not reported, and neither are forms of equal meaning: `COUNTIF(p)`, `SUM(IF(p, 1, 0))` and `COUNT(CASE WHEN p THEN 1 END)` are one definition already. Differences are listed in a fixed order: by kind (the order of the table below), then by fragment, so the JSON is byte-identical between runs, and swapping A and B swaps `row_scope_extra` with `row_scope_missing` and `subset` with `superset` and changes nothing else.

| Kind | Severity | What it reports |
| --- | --- | --- |
| `distinct_vs_rows` | high | `COUNT(DISTINCT order_id)` against `COUNT(*)` or `COUNT(order_id)`: the same function, one side aggregating distinct values. |
| `aggregate_function` | high (medium when one side is `ANY_VALUE` or an approximate function) | `SUM` against `AVG`, `MAX` against `ANY_VALUE`; also a ratio against a single aggregate, or an aggregate against a row-level value. |
| `measure_expression` | high | A different measured column or arithmetic. `*` (rows) against a column is this too, unless the sides differ in `DISTINCT`. Two expressions are the same only when their text is the same or the prover shows them equal in every row. |
| `row_scope_extra` / `row_scope_missing` | high | A condition on side A only / side B only: a `WHERE`, join, `HAVING` or `QUALIFY` condition, or the condition inside the aggregate (`COUNTIF(p)` against `COUNT(*)`). |
| `row_scope_conflict` | high | Two different conditions on the same source columns, with `relation`: `subset`, `superset`, `disjoint`, `overlapping` or `unknown`. |
| `ratio_numerator` / `ratio_denominator` | the highest severity inside | The numerators or denominators differ; `nested` holds the differences inside that part (they are compared like two definitions). A side that reads the rows of the whole ratio does not repeat the ratio's own row scope, grain or fan-out. |
| `zero_denominator` | medium | A zero denominator yields an error on one side and `NULL`, `0` or an IEEE value on the other. |
| `scale` | high; low for rounding alone | A different multiplier (`100 * a / b` against a fraction), offset or rounding. |
| `null_handling` | medium; low for `SUM(COALESCE(x, 0))` against `SUM(x)` | `COALESCE` inside the aggregate on one side only (it changes `AVG` and `COUNT(x)`), `COALESCE` around it, what a group with no matching row yields (`0` or `NULL`), and what a scalar aggregate over no rows yields. |
| `grain` | high when the key sets are incomparable, medium when one rolls up to the other | Different `GROUP BY` keys. `grain_rollup` is `left_finer`, `right_finer` or `incomparable`, by inclusion of the key sets (functional dependencies are not used); a scalar aggregate rolls up from any grouping. |
| `time_window` | high | Date or timestamp conditions that differ: two fixed windows, a rolling window against a calendar month, a clock against a constant. `relation` as for row-scope conflicts. |
| `fanout` | medium | A join that can repeat rows on one side only (or for different reasons). A stated risk, not a measured one. |
| `unresolved` | medium | A part that could not be read on either side, with its reason. |

Severity is a convention per kind, not a measurement of how far two values are apart.

### How conditions are compared

Conditions are compared by what they mean, with the prover's implication (`kumosql_prover::logic::implies`), never by text and never by the clause they were written in: the same condition in a `WHERE` and in an inner join's `ON` is one condition, and so are `x > 5` and `5 < x`, `x IN (1, 2)` and `x = 1 OR x = 2`, or a conjunction in another order. The clause and the model that wrote a condition are reported as context (`clause`, `origin_model`).

1. The row scope and the time window of a side are its conjuncts. A conjunct of A is *covered* when B's whole scope (all its conjuncts together) is proven to imply it, and the same the other way round. A covered conjunct is never reported.
2. An uncovered conjunct is paired with a conjunct of the other side that reads some of the same source columns and is uncovered too, or is *implied only* (covered, with no equivalent on its own side: `status != 'c'` next to `status IN ('a', 'b')`). Pairs are chosen greedily, both-uncovered first, in an order that does not depend on which side is A. A pair is a `row_scope_conflict` (a `time_window` difference when either is a date or timestamp condition) and its `relation` comes from the implication in both directions and from disjointness.
3. An uncovered conjunct with no partner is `row_scope_extra` (A) or `row_scope_missing` (B), or a one-sided `time_window`.

Only a proof counts as "covered" or "equivalent". `subset` means A's condition is proven to imply B's and the converse is not proven (so A is stricter or equal); `disjoint` means no row satisfies both; `overlapping` means neither implication was proven and the prover found a candidate row satisfying both (a candidate, not a proof); anything the prover cannot decide, or that cannot be read as a condition, is `unknown` and is reported as a difference, never as equal. The prover declines to refute comparisons of strings, so two different string conditions are typically `unknown` unless one implies the other (`status IN ('a', 'b')` and `status != 'c'` are decided, for lowercase words). `MetricDiffOptions` states what the prover may assume about source columns (`not_null`, `integer`, `exact`, as `col:proj.dataset.table.column` or without the prefix); the default assumes nothing.

### Limits

- The comparison is of definitions. Arithmetic is compared as written unless the prover can show two expressions equal (`a + b` and `b + a` are reported as different measures).
- A condition of a model is located by its text; a text that occurs twice in a file, or not at all, has no `location` rather than a wrong one. Aggregate-level parts (aggregate function, scale, null handling, grain) name the line of the column's `SELECT` item.
- What an aggregate yields for a group with no matching row, and over an empty input, follow from the function and the condition: they are compared only when the functions agree and both or neither side has a condition inside the aggregate, so a difference is not reported twice.
- A ratio is compared with a ratio part by part; a ratio against a single aggregate is one `aggregate_function` difference (`AVG(x)` is not read as `SUM(x) / COUNT(x)`).

## Prove, counterexample and gap SQL

`kumosql metric-proof <project> --left MODEL.COLUMN --right MODEL.COLUMN [--top N] [--tolerance abs:V|rel:V|V] [--snapshot TIMESTAMP] [--timeout-seconds N]` (`kumosql_refactor::metric_proof::prove_metric_pair`, schema `kumosql/metric-proof/v1`) asks whether two output columns hold the same metric, and answers with one of three verdicts. Everything runs locally; **no SQL is executed**. The SQL the document carries is for you to read and, if you choose, run in your own project.

| `verdict.status` | Means | Does not mean |
|---|---|---|
| `equivalent` | The prover proved that the two metrics return the same rows at the shared grain **under the listed `facts` and `assumptions`**. | That the facts hold in your data (assertions are checked when they run, BigQuery does not enforce keys), or that the definitions are written alike. |
| `different` | A counterexample is in `counterexample`: source rows within the declared constraints (keys, `NOT NULL`, accepted values) on which both metric queries were evaluated and returned different values. | That the difference is large in your data; use `gap_sql` for that. |
| `unknown` | The pair is not proven equal and no counterexample was found. `verdict.reason` is a typed reason (a missing rule, a missing declaration, an unsupported construct, a size limit) with the smallest input that would settle it. | **Equal.** Unknown is never reported as equal. |

### What is compared

When `--left` and `--right` name the same column of the same model, the verdict is `equivalent` with method `identical` and one assumption saying so: nothing is proven or searched. This holds also when the grain is unknown, where `grain.relation` stays `not_comparable` and `gap_sql_unavailable` says why there is no gap SQL. The same query text in two different models is not this case, and a model or column that does not exist is an input error.

1. **Grain.** The two models' grain keys are matched by meaning (the source column each key resolves to). `grain.relation` is `same`, `left_rolls_up_to_right` or `right_rolls_up_to_left`, or `not_comparable` with a typed `kind` (`unresolved_definition`, `key_not_in_output`, `incomparable_keys`, `not_additive`). A finer side is rolled up to the coarser keys only when its value is additive: a plain `SUM`, `COUNT`, `MIN` or `MAX` with no `DISTINCT`, offset or rounding. An `AVG`, a `COUNT(DISTINCT ...)`, a ratio or a rounded value is `not_additive` and nothing is compared.
2. **Proof.** Each model is inlined into a query over its source tables and the pair goes to the prover with the facts the project declares for **source tables** (schema types, `NOT NULL`, unique keys, accepted values from Dataform assertions). `facts` lists the declared premises the proof used, with the `file` of the assertion each comes from; `assumptions` lists every premise the prover states, including its modeling assumptions (for example that runtime errors are not modeled). `facts` that belong to a model rather than a source table are not used.
3. **Counterexample.** When there is no proof, a bounded search looks for source rows on which the two queries differ. A row set is reported only after both queries were evaluated on exactly those rows and the declared constraints were checked in them. The search draws values from the queries' literals and from the accepted values of declared row conditions; it is not exhaustive, so finding none leaves the verdict `unknown` and says why that settles nothing (`verdict.no_counterexample`).
4. **Vacuous differences.** A difference of the diff is listed in `vacuous` only when project facts prove it changes nothing: an extra or missing row condition that holds for every row (`status != 'cancelled'` next to an accepted-values assertion of `paid` and `refunded` on a `NOT NULL` column), or a `COALESCE` default on a measure that is `NOT NULL`. Each entry names the facts used. A vacuous difference does not by itself make the verdict `equivalent`; the verdict is the prover's.

### SQL that is generated

All SQL is checked with `validate_readonly_query` before it is returned, and is never executed by KumoSQL.

- **`gap_sql.summary`** sizes the gap over the real model tables: keys compared, keys on one side only, keys that differ, their share, and the largest and total absolute difference. **`gap_sql.top_keys`** lists the `--top` keys (default 10) with both values and the absolute and relative difference. Keys are joined with a `FULL OUTER JOIN`; a `NULL` key equals a `NULL` key. `--tolerance` makes values within the bound count as equal (numeric values only); `--snapshot` reads both tables `FOR SYSTEM_TIME AS OF` one timestamp.
- **`attribution`** has one entry for each difference that can be turned off alone: a row condition one side lacks (`row_scope_extra`, `row_scope_missing`, `row_scope_conflict`), `distinct_vs_rows`, `null_handling` and `scale`. Its `sql` returns two rows, the unchanged comparison (`baseline`) and the comparison after that single difference is turned off on one side, so the drop in `keys_that_differ` and in the absolute gap is the share of the gap that difference explains. Both sides are rebuilt from their definitions over the one source table they read. A metric that is a ratio, reads more than one table, has parts that could not be read or has a grain or condition that is not over plain source columns gets a typed `blocked` reason instead of SQL.

### Limits

- A model that cannot be inlined (an incremental model, an unresolved template, a nondeterministic function) gets `unknown` with that as the typed reason.
- The prover has no rule that relates `COUNTIF(p)` to `SUM(IF(p, 1, 0))`, or `COUNT(*)` to `COUNT(DISTINCT id)` under a unique key; such pairs are `unknown`, never `different`, and never `equivalent`.
- The counterexample search is bounded (`SearchConfig`: trials and rows per table); a `different` is always a verified one, an `unknown` is open.
- The proof covers the values the two metric queries return at the shared grain. It does not model runtime errors, and it says nothing about the real data beyond the facts it lists.

## Report, acknowledgements and CI

`kumosql metrics consistency [<project>]` (`kumosql_analysis::metrics::metric_consistency`, schema `kumosql/metric-consistency/v1`) turns the candidate clusters and the logic diff into one ranked report. Everything runs locally and offline: **no SQL is executed** and nothing is contacted. A cluster is a group of candidate metrics, not a claim that their values are equal, and a divergence is a difference between two written definitions, not proof that the values differ.

```text
kumosql metrics consistency [<project>] [--select GLOB] [--top N] [--min-score S]
    [--format json|markdown|sarif] [--prove] [--max-proofs N] [--json-link URL]
    [--baseline FILE --fail-on new-metric-divergence]
    [--max-age-days N] [--as-of YYYY-MM-DD] [--data-dir DIR] [--assets PATH]
    [--usage FILE]
    [--malloy DIR]
```

The selection and threshold flags are those of `metric-candidates`. The project argument may come from `project_dir` in the config file.

### Ranking

Clusters are ordered by `score = reach x severity x confidence`, rounded to four decimals, highest first; ties go to a cluster backed by meaning, then to the higher confidence, then to the id. Every cluster carries all three inputs in `ranking`, not only the top ones:

- **Reach** is `1 + model_readers + external_consumers`: the distinct models that read any member, and the distinct consumers outside the project (BI sheets, dashboards and workbooks of `--assets`, and the readers in the exports of `--usage` that name the column; a library caller passes more through `MetricCandidateInput.consumers`).
- **Severity** is the worst open difference between the canonical member and any other member (high 3, medium 2, low 1, none 0), with the counts of each level. A difference that is acknowledged or proven equal is not open; a part that could not be read (`unresolved`) is not counted as a difference here: the diff lists it as a difference of kind `unresolved`, and the report gives the pair the status `unresolved` and does not count it as an open divergence.
- **Confidence** is the candidate score of the cluster, from 0 to 1, with its label (`meaning_backed` or `name_only`).

Each cluster names a **suggested canonical member**: the most read member, then the one whose model declares assertions (not null, unique key, row conditions), then the smaller id. The `rule` and a `reason` say which step decided. It is a suggestion for where to look first, not a statement of which definition is right. `pairs` holds the diff of every other member against the canonical one, in the format of `metric-diff`, with the status of the pair: `identical`, `divergent`, `unresolved`, `acknowledged`, `stale_acknowledgement` or `proven_equivalent`. `COUNTIF(p)` against `SUM(IF(p, 1, 0))` is no divergence.

`--top N` and `--min-score S` limit `clusters` and say what they left out in `summary`. The flat `divergences` list always holds every divergence of every cluster, whatever was shown, so a report is a complete baseline.

`--prove` adds the [`metric-proof`](#prove-counterexample-and-gap-sql) verdict of each open pair of warehouse columns (each proof is limited to 30 seconds, or to `--timeout-seconds N`; `--search-trials`, `--search-rows` and `--search-seed` bound the search for a difference). By default at most 25 pairs are proved, ordered by cluster rank score highest first; `--max-proofs N` changes that cap and `--max-proofs 0` removes it. When proving runs, `summary.proofs_attempted` and `summary.proofs_skipped` report how many pairs were proved or skipped due to the budget (and `settings.max_proofs` records the cap when bounded). A proof never upgrades an `unknown`: an `equivalent` verdict marks the pair `proven_equivalent`, a `different` one is shown beside the diff, and `unknown` keeps its typed reason. A pair that involves a BI field has no warehouse query to prove and stays `unknown`.

### Acknowledging a known difference

Some metrics are meant to differ (a percentage against a fraction, a net against a gross). Record that in the crosswalk instead of arguing with the report each time:

```text
kumosql metrics acknowledge <model.column> <model.column> <project> --explanation TEXT [--evidence TEXT] [--renew] [--as-of YYYY-MM-DD] [--data-dir DIR]
```

This writes a `differs` entry with today's date as `verified_at` to `crosswalk.json` in the data folder (`KUMOSQL_HOME`, `--data-dir` or the platform folder), through the same code and write safeguards as the equivalence store: only a `kumosql` command writes to your real data folder, the columns must exist in the project, and a column has one entry per table pair (`--renew` replaces the entry of exactly this pair). The report reads the same file.

A pair covered by a fresh entry is `acknowledged`: the report shows the explanation, the evidence and the age, and the pair is **excluded from the gate**. An acknowledged pair never fails a gate. A cluster whose every difference is acknowledged has status `acknowledged`.

Expiry is opt-in. With `--max-age-days N` (or `metrics.acknowledgement_max_age_days` in the config file, which the flag beats) an entry older than N days, or an entry with no `verified_at`, is **stale**: it is listed under `acknowledgements.stale` with its age, the pair gets the status `stale_acknowledgement`, and it **no longer suppresses**: the divergence is open again and can trip the gate. Without a maximum age nothing expires. An entry whose column is no longer an output column of its model is listed under `acknowledgements.orphaned` (`column_not_found`). The report ages entries at `--as-of` (default: today), so a CI run can be reproduced.

The crosswalk lives in the data folder, not in the project. For CI, check a crosswalk folder into the repository and pass `--data-dir`.

### The CI gate

`--baseline FILE` takes a previous `kumosql/metric-consistency/v1` document and adds a `gate` to the report. A divergence is identified by its pair (the two metrics, in either order) and its kind of difference. It is **new** when that identity is not in the baseline and the pair is not acknowledged. With `--fail-on new-metric-divergence` a new divergence makes the command exit with status **3** after printing the whole document (and, for the Markdown format, naming the gate at the top); stderr gets one line. `--fail-on` without `--baseline` is an input error (status 2). Without `--fail-on` the `gate` is reported and the status stays 0.

```text
kumosql metrics consistency . --format json > baseline.json          # on the main branch
kumosql metrics consistency . --baseline baseline.json --fail-on new-metric-divergence --format markdown
```

The baseline is a complete list of the divergences of its run, so the gate does not depend on `--top`. Pairs are compared with the canonical member of their cluster; when a change makes another member canonical, the pairs change and may read as new until the baseline is refreshed.

### Pull request comment and SARIF

`--format markdown` prints a comment of at most 60,000 characters (GitHub's limit is 65,536): the top clusters first, then a note of how many were left out. It links the full report with `--json-link URL` (an `http://` or `https://` URL, for example the CI artifact), and without a link it says that the full report is the JSON document and how to produce it. `--format sarif` prints SARIF 2.1.0 with one result per open divergence, located at the member's definition. The renderer is shared with `change-report`, `untangle` and `project-checks` ([Markdown and SARIF for pull requests](ci-output.md)).

### In a change report

`kumosql change-report` adds `metric_consistency.findings`: a **new member** of a cluster (or a new cluster), and a member whose definition now **diverges** from another member of its cluster. Each finding names the cluster and the new kinds of difference (against which member, with severity and explanation); differences the base project already had are not reported. A change that touches no metric has an empty list.

### Malloy semantic measures

`kumosql metric-candidates` and `kumosql metrics consistency` take `--malloy DIR` (repeatable): the measures of the `.malloy` files in the folder are compared with the warehouse columns and with each other, as external members named by file, source and measure. `malloy` in the report counts the files and measures, and `not_read` lists what could not be read. Files that `malloy_ignore` of `kumosql.yaml` names are left out.

A measure is compared at the table that its source reads. When that table is a model of the project, the measure is not traced through the model to the raw columns, so it can match a warehouse column of the same meaning by name only.

Library callers can lower parsed Malloy measures (`MalloySources` or `MalloyModel`) into canonical `MetricDefinition`s via `kumosql_analysis::metrics::lower_malloy_measures_for_pipeline` (and `metric_consistency_with_malloy`). Supported forms include method-style and SQL-style `sum`, `count`, `count_distinct`, `avg`, `min`, and `max`, ratio measures (`a / b`, `SAFE_DIVIDE(a, b)`, trailing/leading scale factors such as `* 100`), sibling measure references (a `{ where: ... }` on a reference adds to the measure's own filters), measure-level `{ where: ... }` predicates, and source-level `where:` filters normalized against the pipeline's resolved table names. As in Malloy, `count(x)` and `x.count()` count distinct values. Filters follow Malloy's NULL handling: `!=` and `not` keep NULL rows. Unrecognized expressions remain visible with an `unresolved` reason.

### Limits

- Divergences are differences between written definitions under the logic diff's rules; see [limits](#limits-2). The report does not know which side is right, and a cluster only groups metrics that look alike.
- Differences are taken against the suggested canonical member, not between every pair of members.
- Consumers outside the project are known only from `--assets`, from `--usage` ([consumer exports](external-consumers.md)) and from callers of the library; the report does not read BI tools it was not given. A read in `--usage` that does not say which columns it uses counts for no metric, and `usage.reads_without_columns` counts such reads.
- A baseline written by a different version of the tool keeps its meaning only while the difference kinds are unchanged.
