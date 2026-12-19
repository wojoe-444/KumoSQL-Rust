# Metric consistency

Two output columns can carry the same name and different meanings: one counts refunds that were not fraud, the other counts all of them; one is computed over only the last 90 days; one joins a table that can repeat its rows. KumoSQL reads the SQL and states what each output column is, in one canonical form that two columns can be compared by. It reports what it read. It does not judge whether a difference matters.

Everything runs locally and offline. No SQL is executed.

## Metric definitions

```
kumosql metric-definition <project-dir> [--model MODEL [--column COLUMN]] [--assume-grain ...] [--schema FILE]
```

```rust
use kumosql_analysis::metrics::{metric_definition, MetricDefinitionOptions};

let def = metric_definition(&pipeline, "daily_refund_rate", "refund_rate_pct", &MetricDefinitionOptions::default());
```

The CLI prints `kumosql/metric-definition/v1` JSON (schema: `crates/kumosql-api/schemas/v1/metric-definition.schema.json`, also printed by `kumosql schema metric-definition`). The library exposes `metric_definition`, `model_metric_definitions` and `metric_definitions`; the last returns every column of every model sorted by model and column, independent of the order the models were loaded in. In Python, `kumosql.metric_definition(project_dir, model=None, column=None)`.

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
| `name` | 0.50 | Weighted word overlap (below) | the words of each name, the words both have, whether both carry a unit-family word, whether the names say different kinds of number |
| `description` | 0.15 | Overlap of the content words of the `columns:` descriptions (and docs): shared weight divided by the weight of the shorter description; 0 below two shared words | the words matched; whether both have a description |
| `meaning` | 0.25 | From the metric definitions (below) | shared source columns and tables, aggregate family of each, shared numerator and denominator sources |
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

A cluster lists its members (sorted), every candidate pair between them and the mean pair score. Its `id` is `mc-` and the first 12 hex digits of the SHA-256 of the sorted member keys. Names alone reach 0.5 at most, so with the defaults two names that are one name after normalization are a strong pair, and a name that is only close to another needs support from the other signals.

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
