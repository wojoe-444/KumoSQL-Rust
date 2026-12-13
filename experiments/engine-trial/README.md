# DuckDB and DataFusion as independent executors and rewrite sources (#314)

This experiment runs one synthetic corpus on KumoSQL's native evaluator (`kumosql-eval`), on two pinned DuckDB command-line programs through the shipped `kumosql-duckdb` path, and on a pinned DataFusion wheel. It compares typed results and reads optimized plans. It maps a few plan changes back to GoogleSQL and lets KumoSQL alone decide each candidate with the #302 admission API.

**KumoSQL admitted two of seven proposals under the default policy.** Both engines agreed on each pair, counting an error on both sides as agreement. Of the five proposals KumoSQL refused, two changed the result in the native evaluator on the synthetic data. The table below also shows three reruns with different premises or permissions.

The crate has its own `[workspace]`, as [`rule-research`](../rule-research) does. Root builds, tests, CI and releases never compile it. No production code, shared index or CI file changes. Deleting the directory removes the experiment. The corpus is invented for this experiment: seven tables of at most 8 rows, 59 queries. No query or data comes from a person, a project or a warehouse. Nothing contacts the network apart from the one-time wheel download by `uv`.

## Pins and isolation

| Engine | Pin | How it runs | Bounds |
| --- | --- | --- | --- |
| `kumosql-eval` | `29d5bcf` for recorded measurements | in process | synthetic inputs only |
| DuckDB | CLI v1.5.6 (`069cc9f9b5`) and v2.0.1 (`8d78114e90`), official Windows builds | `kumosql_sql::validate_readonly_query`, then `kumosql_duckdb::translate_sql` (the strict translation `q run --duckdb` uses), then `DuckDb::run`: `-readonly`, `enable_external_access=false`, no extension autoload, locked configuration, private empty home | 60 s per query (600 s at scale). The backend has no thread setting, so DuckDB used its default |
| DataFusion | `datafusion==55.0.0`, `pyarrow==26.0.1` (Python 3.12, `uv.lock`, wheels only, `exclude-newer = 2026-11-28`) | in-memory Arrow tables, `SessionContext` | 2 target partitions, 1 GiB greedy memory pool |

[DuckDB containment](../../crates/kumosql-duckdb/src/lib.rs) is unchanged. Scored queries only use the shipped backend. Experiment code uses the CLI directly in two places. It builds the synthetic database file in a temporary folder, in write mode with external access off. It reads `EXPLAIN` output with `-readonly`, external access off and the configuration locked. The backend has no plan entry point.

DataFusion is not linked as a Rust crate. That would mean a large source build. The Python runner records its results in `results/datafusion-55.0.0.json`, and the Rust tests read that file.

## The common subset

Each case runs the same GoogleSQL text everywhere. DataFusion has no GoogleSQL dialect. When the text fails there or means something else, the case adds a documented respelling (`datafusion` in [`corpus/cases.json`](corpus/cases.json)). Both runs are recorded.

The subset on which all three engines return the same rows for this data. The column types match too, except that DuckDB returns `SUM` of INT64 as HUGEINT:

* bags with duplicates, `DISTINCT`, `UNION ALL`, `EXCEPT DISTINCT`, `INTERSECT DISTINCT`, `COUNT(DISTINCT)`;
* NULLs in inner, left and full joins, `NOT IN` against a set containing NULL, `IN (1, NULL)`, `NOT` over an UNKNOWN comparison, `COUNT`/`SUM` on empty input, `HAVING`, `COALESCE`;
* correlated `EXISTS`, scalar subqueries, `SUM() OVER (PARTITION BY ...)`;
* `AVG` of INT64 (FLOAT64), `MIN`/`MAX` at the INT64 bounds, the FLOAT64 grouping of `-0.0` with `0.0`, `NOT (x < 1.0)` with NaN, string comparison by code point.

The remaining cases fall into the classes below. Each class is recorded with a reason in the corpus. The Rust tests fail if a class changes or loses its reason.

### DuckDB through the shipped translation (both versions identical)

| Class | Cases | Cause |
| --- | --- | --- |
| type difference (5) | `group_nulls`, `empty_aggregate`, `having`, `window_sum`, `sum_type` | `SUM` of INT64 returns HUGEINT. The values agree. Known from #307 (`wider_integer`) |
| missed error (1) | `sum_overflow` | `SUM` widens to HUGEINT and returns 9223372036854775808 where BigQuery raises an overflow. #307 lists this for `SUM(DISTINCT)` |
| wrong result (3) | `nan_greater_equal`, `nan_self_equal`, `float_order` | NaN is DuckDB's greatest DOUBLE and equals itself. `x >= 1.0` and `x = x` are true for NaN, and `ORDER BY x` puts NaN after infinity. In BigQuery, ordering comparisons with NaN are false, `NaN = NaN` is false, and NaN sorts right after NULL. **The translation does not close these differences.** [`googlesql-duckdb-translation.md`](../../docs/googlesql-duckdb-translation.md) lists only the NaN join-key case |
| engine error (1) | `p_error_original` | DuckDB evaluates the fallible ON conjunct on `z`'s row `(9, 0)`, which no row of `r` reaches (see the proposals) |
| refused (2) | `int_division`, `unnest_array` | No translation rule for `DIV`. `UNNEST` is refused in a person's query. Both refusals are safe |
| both error (6) | overflow in `+` and negation, division by zero (INT64 and FLOAT64), `CAST('x' AS INT64)`, the error candidate | Consistent |

### DataFusion 55.0.0

As written, 8 of the 59 texts need a respelling. Seven are refused (`IF`, `COUNTIF`, `DIV`/`MOD`, `SAFE_CAST`, the type names `INT64`/`FLOAT64`, `UNNEST ... AS x`). One runs silently wrong: `7 / 2` is INT64 division and returns 3, not 3.5.

After respelling:

| Class | Cases | Cause |
| --- | --- | --- |
| wrong result (10) | `order_nulls_asc`, `order_nulls_desc`, `order_strings`, `limit_offset`, `qualify_first`, `float_order` | NULLs sort last when ascending and first when descending, the reverse of BigQuery. This holds inside window `ORDER BY` too |
| | `nan_greater_equal`, `nan_self_equal` | NaN as in DuckDB |
| | `cast_round` | `CAST(2.5 AS BIGINT)` truncates to 2. BigQuery rounds half away from zero to 3 |
| | `concat_null` | `CONCAT` skips a NULL argument. BigQuery returns NULL |
| missed error (4) | `add_overflow`, `sum_overflow`, `negate_min`, `float_divide_by_zero` | INT64 `+`, `SUM` and negation **wrap silently**. FLOAT64 division by zero returns ±Infinity or NaN |
| engine error (1) | `p_error_original` | As in DuckDB |
| type difference (1) | `string_length` | `LENGTH` returns INT32 |
| both error (3) | INT64 division by zero, `CAST('x' AS BIGINT)`, the error candidate | Consistent |

### Beyond the native evaluator

`kumosql-eval` declines one case: `MIN`/`MAX` over FLOAT64 that mixes NaN and numbers. Both engines answer `(-Infinity, NaN)`. The corpus has no reference to check that answer against, so it is coverage without evidence.

## Plans, proposals and admission

`results/datafusion-55.0.0.json` records DataFusion's optimized logical plans, and `results/duckdb-*.json` records DuckDB's `EXPLAIN` output for cases marked `plan`. [`tests/proposals.rs`](tests/proposals.rs) pins a marker from each plan, so every proposal traces to a change an engine actually made. Each candidate was mapped back by hand and keeps the original aliases (`t`, `u`, `z`) and output names.

Each candidate is reparsed and verified as a whole by `kumosql_rewrite::verify_rewrite_admitting`. The schema declares only complete column lists and types (`schema()` in the test), and the observation is bags with names. Unless a row says otherwise, the policy is `AdmissionPolicy::default()`.

| Proposal | Engine change | Candidate | Decision | Reasons | `kumosql-eval` on the corpus | Engines |
| --- | --- | --- | --- | --- | --- | --- |
| `filter_below_left_join` | DataFusion `push_down_filter`, DuckDB filter pushdown | `... FROM (SELECT k, v FROM t WHERE v > 5) AS t LEFT JOIN u ...` | **permitted** | `proven` (unconditional; no operation can fail) | same | same |
| `outer_join_to_inner` | DataFusion `eliminate_outer_join`, DuckDB `INNER` | `LEFT JOIN` → `JOIN` under `WHERE u.w > 0` | **permitted** | `proven` | same | same |
| `negated_less_than` | DataFusion `simplify_expressions`, DuckDB's optimizer: `Filter: f.x >= Float64(1)`, `Filters: x >= 1.0` | `WHERE x >= 1.0` for `WHERE NOT (x < 1.0)` | **refused** | `unmet_condition` (`f.x is not NaN`) | **differ** (the NaN row) | same |
| ″ with `f.x` declared `not_nan` | | | refused | `external_premise` | differ | same |
| ″ with the declaration authorized (`authorized_facts`) | | | permitted | `proven`, `authorized_premise` | differ: only as true as the declaration, which the corpus data breaks | same |
| `on_conjunct_below_left_join` (#302 FJ-5 shape) | DataFusion `Filter: Int64(10) / z.w = Int64(5)` below the join, DuckDB likewise | `LEFT JOIN (SELECT k, w FROM z WHERE 10 / w = 5) AS z ON r.k = z.k` | **refused** | `out_of_scope` (successful runs only) | **differ**: rows vs a division-by-zero error | same (both error) |
| ″ with `accept_error_scope` | | | permitted | `proven`, `authorized_premise` | differ | same |
| `common_subexpression` | DataFusion `common_sub_expression_eliminate` (`__common_expr_1`), DuckDB two projections | `SELECT k, a, a * 2 AS b FROM (SELECT k, v + v AS a FROM t)` | refused | `out_of_scope`: `v + v` can overflow, so the proof covers successful runs only. Conservative: both sides raise the same errors | same | same |
| `exists_to_in` | DataFusion `decorrelate_predicate_subquery` (`LeftSemi Join`), DuckDB `SEMI` | `WHERE k IN (SELECT k FROM u)` | refused | `inconclusive` | same | same |
| `statistics_filter` | DuckDB 2.0.1 `Expression: k <= 3` (from the data's range; 1.5.6 does not add it) | `... EXISTS (... AND u.k <= 3)` | refused | `witness`: the prover finds a database where they differ | same on this data | same |

The dialect trap is `negated_less_than`. Both engines rewrite `NOT (x < 1.0)` to `x >= 1.0` in their own plans. That is sound where NaN is the greatest value, and both engines give the same answer for the two queries. Under BigQuery semantics the rewrite drops NaN rows, and #302 refuses it with the missing no-NaN condition. The error case follows the same pattern. Both engines already apply the pushdown, so both raise an error on the original as well. Their agreement therefore reflects their own optimizer, not BigQuery.

### Changes that do not map back

* **Physical choices with no SQL meaning.** Examples are the join build side (DuckDB runs `LEFT` as `RIGHT` with the inputs swapped), hash or perfect-hash aggregation, partitions and scan projections (`TableScan projection=[k, v]`).
* **Generated bindings.** `__correlated_sq_1`, `__scalar_sq_1`, `__common_expr_1` and DuckDB's positional `#0` need fresh names. The CSE candidate above uses `a`, which is safe only because no column `a` is in scope. A mapper must check for capture.
* **Join kinds GoogleSQL cannot write.** `LeftSemi`, `LeftAnti ... null_aware` (DataFusion's `NOT IN`), and DuckDB's `MARK` join under `NOT SUBQUERY`. The only GoogleSQL forms are `EXISTS`, `IN` and `NOT IN`. `NOT IN` and `NOT EXISTS` differ on NULLs, which is exactly the distinction `null_aware` carries.
* **Data-dependent facts.** DuckDB's statistics filter (`k <= 3`) and its range-based narrowing casts (`CAST(#0 AS TINYINT)` in `scalar_subquery`) hold only for the current data. The `statistics_filter` row shows what happens when such a fact is mapped.
* **Translation artifacts.** DuckDB plans show the shipped translator's own guards, for example `CASE WHEN w = 0 THEN error('division by zero') ...`. They are not optimizer changes.
* **Type coercions** (`Int64(5)`, `CAST(... AS BIGINT)`): engine types, not GoogleSQL ones.

## Measurements

All measurements come from one Windows 11 machine. Times are medians: DataFusion of 5 runs, Rust of 3, and 1 for native scale runs at 10⁵ rows and above. Corpus tests ran in a debug build and scale in `--release`. DuckDB times include translation and the two CLI processes the backend starts per query (`DESCRIBE`, then the run).

### Setup and dependency cost

| | `kumosql-eval` | DuckDB 1.5.6 | DuckDB 2.0.1 | DataFusion 55.0.0 |
| --- | --- | --- | --- | --- |
| Added dependency | none (already a workspace crate) | CLI 37.0 MB (12.9 MB zip). Already the optional `kumosql-duckdb` prerequisite | CLI 62.9 MB (19.9 MB zip) | wheels: `datafusion` 45.7 MB, `pyarrow` 29.1 MB; venv 230 MB; Python 3.12 |
| Install | built with KumoSQL | download | download | `uv sync`: 3.6 s cold, nothing built |
| Start-up | none | ~72 ms process floor per query (`SELECT 1`) | ~125 ms | `import` 145 ms once, context 1.1 ms |
| Load the corpus | in memory, < 1 ms | 941 ms (first run) setup, 43 ms open | 89 ms setup, 54 ms open | 0.6 ms |
| Per corpus query | 59 queries ≈ 20 ms in total (debug) | median 87 ms | median 136 ms | median 0.32 ms (max 0.78) |

The experiment's own Rust build compiles `kumosql-eval`, `-prover`, `-rewrite`, `-duckdb` and `-sql`. The first debug test build took 1 min 46 s at `-j 2` (no debug info, no incremental) and 0.5 to 0.7 GB. The release build for the scale test took 10 min and about 0.5 GB more.

### Scale

Each run uses a generated `big(k, v)` of n rows with `k = i mod 1000` and `v = (i · 7919) mod 10007 − 5003`, plus `dim(k, w)` of 1,000 rows. All three engines returned the same checksum (rows, Σn, Σs) at every size ([`tests/scale.rs`](tests/scale.rs), `results/scale-*.json`).

| rows | query | `kumosql-eval` | DuckDB 1.5.6 | DuckDB 2.0.1 | DataFusion |
| ---: | --- | ---: | ---: | ---: | ---: |
| 10³ | `GROUP BY k` | 1.9 ms | 80 ms | 114 ms | 0.8 ms |
| 10⁴ | | 13.6 ms | 76 ms | 115 ms | 0.8 ms |
| 10⁵ | | 124 ms | 78 ms | 123 ms | 1.1 ms |
| 10⁶ | | 1.34 s | 79 ms | 118 ms | 4.5 ms |
| 10³ | `JOIN dim ... GROUP BY w` | 266 ms | 74 ms | 114 ms | 1.0 ms |
| 10⁴ | | 2.45 s | 88 ms | 127 ms | 1.0 ms |
| 10⁵ | | 24.6 s | 86 ms | 131 ms | 1.6 ms |
| 10⁶ | | 224 s | 77 ms | 117 ms | 6.8 ms |

The native join grows with n × 1,000, at about 0.22 µs per row pair. The evaluator appears to compare every pair. Loading 10⁶ rows took 69 ms natively, 215 ms into Arrow from Python lists, and 90 to 330 ms for DuckDB to build the database file (4.7 MB). Every DuckDB time is within its process floor.

### Useful coverage

The native evaluator runs 58 of the 59 cases.

| | Agrees | Consistent error | Type only | Semantic difference | Refused |
| --- | ---: | ---: | ---: | ---: | ---: |
| DuckDB (shipped translation, both versions) | 40 | 6 | 5 | 5 (3 wrong, 1 missed error, 1 engine error) | 2 |
| DataFusion, respelled | 39 | 3 | 1 | 15 (10 wrong, 4 missed errors, 1 engine error) | 0 |
| DataFusion, as written | 33 | 2 | 1 | 15 (10 wrong, 4 missed errors, 1 engine error) | 7 |

## Recommendations

**Delegate:**

1. **Use DuckDB for larger local executions** through the shipped contained backend on the subset with recorded agreement. On this machine the median time for each of the two scale queries stayed below 150 ms through a million rows. Use caller-local or synthetic data. Treat a DuckDB difference as a lead for investigation, as in #307.
2. **Proposal mining from optimizer plans.** Both engines found standard logical changes, such as pushdown, outer-join elimination, decorrelation and CSE, on queries KumoSQL already parses. Every candidate must then pass `verify_rewrite_admitting` on its own. A mapper would need fresh-name capture checks and would have to discard physical, data-dependent and engine-type changes.
3. **Differential evidence for `kumosql-eval`** on typed synthetic bags in the agreeing subset. It is cheap: DataFusion needs under 1 ms per query, and DuckDB needs one process pair per query.

**Keep the following checks in KumoSQL.** The engines differ from the native evaluator in how they handle NaN, INT64 overflow, division and cast errors, NULL ordering, rounding, string concatenation, and aggregate types. Which engine disagrees depends on the case. Neither engine can certify BigQuery error placement, determinism or the missing reference result for MIN/MAX with NaN. KumoSQL must verify every candidate independently.

**Do not adopt DataFusion as an execution oracle without a translator.** Unlike the DuckDB path, it has no translator that refuses or closes differences, and its silent INT64 wrap-around hides errors that BigQuery raises. Its plans are still a cheap and readable source of proposals.

**Follow-ups this trial suggests** (not done here; no production change):

* #345 tracks the wrong NaN comparison and ordering results and the missed INT64 `SUM` overflow. Check both DuckDB versions after correcting or refusing the translation.
* `DIV` has no DuckDB translation, which is a safe refusal and a coverage gap.
* `kumosql-eval` would need a hash join before larger native executions are practical.
* The #302 API refuses CSE because `v + v` can fail. An error-preserving discharge, where both sides evaluate the same fallible expressions on the same rows, would admit it.

## Caveats

* The corpus has 59 queries on tables of 3 to 8 rows. It is a probe of known traps, not a conformance suite. #307's 3,716 cases measure translation coverage.
* The reference is `kumosql-eval`, not BigQuery. Where BigQuery leaves the evaluation order open, the evaluator's reading is one admissible order. For example, it stops at a FALSE conjunct, so the `z` row `(9, 0)` never reaches the division in the original.
* The comparison treats `-0.0` as equal to `0.0` and NaN as equal to NaN, as #307 does. A relative tolerance of 1e-12 applies only when the evaluator marks a result inexact.
* Proposals were mapped by hand from plans. No automatic mapper exists, and no proposal is applied anywhere.
* The DataFusion classes come from the recorded file. After changing the corpus or the pin, rerun `run.py`. The Rust tests check the recorded SQL and validate the `ordered` flag against the native evaluator. `run.py --check` preserves row order for these five queries and compares the rest as multisets. It folds floating-point negative zero into positive zero because either sign can label a group.
* DuckDB 2.0.1 prints an "agent mode" banner when the environment sets `AI_AGENT`. The version reader skips it, and in these runs the backend's JSON protocol was unaffected.
* Timings vary with the machine and its load. The DuckDB numbers mostly measure process start-up. A linked or long-lived DuckDB would be faster, but it would be a different containment design.

## Running it

From the repository root. The `uv` environment and cache may live anywhere. These runs used a temporary folder through `UV_PROJECT_ENVIRONMENT` and `UV_CACHE_DIR`.

```sh
# DataFusion: record outcomes, plans and timings (add --scale for results/scale-datafusion.json)
uv run --project experiments/engine-trial/datafusion --locked python -I experiments/engine-trial/datafusion/run.py --scale
# DataFusion: rerun and compare with the record, writing nothing
uv run --project experiments/engine-trial/datafusion --locked python -I experiments/engine-trial/datafusion/run.py --check

cd experiments/engine-trial
# Offline tests, plus DuckDB when a CLI is found (else an explicit SKIPPED line)
cargo test -j 2
# Record results/duckdb-*.json, native.json and proposals.json
ENGINE_TRIAL_RECORD=1 ENGINE_TRIAL_REPEAT=3 cargo test -j 2
# Scale (about 4.5 minutes, most of it the native join at 10^6 rows)
ENGINE_TRIAL_RECORD=1 cargo test -j 2 --release --test scale -- --ignored --nocapture
cargo fmt --check
cargo clippy --offline -j 2 --all-targets -- -D warnings
```

Set `ENGINE_TRIAL_DUCKDB` to one or more CLI paths separated like `PATH` entries. Explicit paths must exist. Without it the tests look under `%LOCALAPPDATA%/KumoSQL-dev/duckdb-cli-v{1.5.6,2.0.1}/bin/` and skip missing CLIs. Each selected CLI must report a version and revision from the pins above. `Cargo.lock` started as a copy of the lockfile in [`rule-research`](../rule-research).

| File | Contents |
| --- | --- |
| `corpus/cases.json` | Tables, the 59 queries, DataFusion respellings, and recorded classes with reasons |
| `datafusion/run.py`, `pyproject.toml`, `uv.lock` | The pinned DataFusion runner |
| `src/lib.rs` | Corpus, typed cells, classification, the native and DuckDB runners |
| `tests/datafusion.rs` | Native against the recorded DataFusion results (offline) |
| `tests/duckdb.rs` | Native against each DuckDB CLI through the shipped backend |
| `tests/proposals.rs` | Plan markers, engine agreement, and the #302 decision for each proposal |
| `tests/scale.rs` | Opt-in scale timings and cross-engine checksums |
| `results/` | Recorded outcomes, plans, timings and decisions |
