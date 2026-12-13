# kumosql-regression-bench

Development-only offline regression benchmark. It restores, at a small and reviewable scale, three archived evals of the Python reference: [real BigQuery projects](../../docs/upstream/docs/evals/bq-real-corpora.md), [engine test suites](../../docs/upstream/docs/evals/engine-suites.md) and [BigQuery behaviour](../../docs/upstream/docs/evals/bigquery-behavior-eval.md) (#309). It complements the GoogleSQL compliance fixtures in [`kumosql-googlesql-fixtures`](../kumosql-googlesql-fixtures/README.md) (#304) and does not read them.

The crate is `publish = false`. No shipped crate depends on it, and it adds no build script, executable or network access. Its dependencies are workspace crates plus `serde`, `serde_json` and `sha2`, which the workspace already uses.

```sh
# Offline sample: part of the default workspace tests. No network, credentials or warehouse.
cargo test -p kumosql-regression-bench
cargo test -p kumosql-regression-bench --test offline_sample -- --nocapture   # prints the counts

# The same run as a report, then a replay of one case with its details.
cargo run -p kumosql-regression-bench --example bench
cargo run -p kumosql-regression-bench --example bench -- --id bq_edge:qualify-05 --details
```

## What maps to what

| Archived eval | Rust APIs exercised here | Fixtures here | Rust coverage elsewhere | Missing, by priority |
| --- | --- | --- | --- | --- |
| Real BigQuery projects (13 projects, 385 files) | `kumosql_sql::{parse_statements, format_sql}`, `kumosql_types::infer_query`, `kumosql_rewrite::apply_rules` (canonical order), `kumosql_pipeline::loader::load_sqlx_project_with`, `Pipeline::{from_sql, table_reads, output_columns}` | 3 Dataform projects (28 SQLX files) and 3 BigQuery SQL files at the archived pins | `security-analytics` is vendored in `kumosql-mcp` (agent-floor bench); Jaffle Shop lineage in `kumosql-pipeline`; DataHub/OpenLineage lineage goldens | 1. The 8 other projects as extended inputs (`--dataform`, `--sql`), especially `snowplow-web` (JavaScript constants, `EXECUTE IMMEDIATE`) and `marketing-jumpstart` (computed datasets, JS `publish()`). 2. Column-level lineage expectations (only output column names are checked). 3. Timing of the two large bigquery-utils views. |
| Engine test suites (DuckDB SLT, SQLite SLT, SQLGlot fixtures) | the same rewrite pipeline, `kumosql_eval::{evaluate, results_equal}` | SQLite `select1.test` (every 10th of 1,000 queries) | none before this crate | 1. More SQLite SLT files as extended inputs (`--slt`). 2. DuckDB SLT: mostly DuckDB-only syntax; the in-memory evaluator runs GoogleSQL only, so most cases would be `foreign_dialect` or excluded setup. 3. SQLGlot optimizer fixtures. |
| BigQuery behaviour, edge cases | the rewrite pipeline, `kumosql_eval` | 56 original synthetic probes and independent expectations | `kumosql-prover` analyst fixtures, `proof_challenge`, rewrite adversarial tests | 1. Run the 967 archived cases from a local `--edge` file. 2. Reserve the separate 662-case historical holdout for a final measurement. |
| BigQuery behaviour: GoogleSQL compliance queries | — | — | `kumosql-googlesql-fixtures` (#304) and its scorers | Not duplicated here. |
| BigQuery behaviour: BigQuery Utils UDF tests (807 cases) | `kumosql_eval` on the UDF body inlined with each test's inputs | 13 UDFs, 49 test cases, `test_cases.js` whole | none; `kumosql-duckdb` holds a BigQuery-to-DuckDB translation that needs the optional `duckdb` program | 1. The other SQL UDFs. 2. The archived eval scored the DuckDB translation; that needs the `duckdb` program and belongs with `kumosql-duckdb`. |

## Sources

Every vendored file has its upstream path, pinned commit, licence and SHA-256 in [`fixtures/sources.json`](fixtures/sources.json), with how it was selected and adapted. `tests/manifest.rs` recomputes the hashes and refuses unlisted files; `fixtures/.gitattributes` keeps the bytes as fetched.

| Source | Family | Upstream @ commit | Licence | Taken |
| --- | --- | --- | --- | --- |
| `dataform-stackoverflow` | dataform | dataform-co/dataform-example-project-bigquery @ `94e6d74` | MIT | the whole project (10 SQLX files) |
| `terashim-ga4` | dataform | terashim/dataform-google-analytics-4-example @ `7149273` | MIT | the whole project (4 SQLX files, `includes/`) |
| `wintermi-movielens` | dataform | wintermi/movielens-dataform @ `2b94a9d` | Apache-2.0 | the whole project (14 SQLX files) |
| `basedosdados` | bigquery_sql | basedosdados/sdk @ `df859a6` | MIT | the first 3 `bases/*/*/publish.sql` by path, renamed after their folders |
| `sqlite-slt` | engine | gregrahn/sqllogictest @ `c93ac41` | public-domain dedication, MIT or CC0 at the user's choice | `test/select1.test`, unmodified |
| `bq-edge` | bq_edge | original SQL in the format of walterogozaly/KumoSQL @ `6ab36e9` | MIT for the new fixtures | 56 independently authored queries with typed input values |
| `bigquery-utils-udfs` | bq_udf | GoogleCloudPlatform/bigquery-utils @ `d5bde4f` | Apache-2.0 | `udfs/community/test_cases.js` and 13 UDF files, unmodified |

The commits are the archived evals' pins, except the SQLite mirror, whose commit was recorded when it was fetched on 2026-12-12. Adaptations, all recorded in the manifest:

- **bq-edge.** The Python archive has no license file at the pin. The sample contains no archived case records or SQL. `tables.json` transcribes the input values into GoogleSQL types for compatibility with local replay. It preserves signed zero, NaN and an in-memory NULL array. The new queries exercise NULL predicates, arrays, nested fields, grouping, join multiplicities, numeric boundaries, windows and guarded evaluation.
- **bigquery-utils.** At run time the harness inlines each SQL UDF body: parameters become `CAST(input AS declared type)` (the input itself for `ANY TYPE`), a `${ref("other")}(...)` call to another vendored UDF is inlined the same way, the body is cast to its `RETURNS` type, and a `${self()}` left in an `ERROR()` message becomes `fn.<name>`. The case is `SELECT <inlined> AS v` against `SELECT (<expected_output>) AS v`.
- **basedosdados.** Renamed after their folders, as the archived copy did.

`sources.json` also lists what was left out and why: the 8 other real projects, `security-analytics` (already vendored), DuckDB SLT and SQLGlot fixtures, TPC queries, the GoogleSQL compliance queries (#304), `heldout.json`, dbt projects and sources without a licence that allows copying.

## How a case is scored

Case IDs are `<family>:<source>/<path>` (Dataform, BigQuery SQL), `engine:<source>:<line of the query record>`, `bq_edge:<synthetic id>`, `bq_edge:local/<archived id>` and `bq_udf:<source>/<udf>#<n>`.

| Check | Evidence | Families | What holds |
| --- | --- | --- | --- |
| `parse` | structural | all | `parse_statements` reads the text, SQLX included. |
| `format_reparse` | structural | dataform, bigquery_sql | `format_sql` succeeds; the output parses into as many statements; a second format changes nothing; every `${...}` expression is kept and no backticked name is new or respelled. |
| `types` | structural | dataform, bigquery_sql | `infer_query` with an empty catalog returns output columns (the shape, not source types). |
| `rewrite` | proof | dataform, bigquery_sql | The canonical rule order runs. A change KumoSQL trusts (`unchanged` or `proven`) must still parse and keep every `${...}` expression and backticked name. Nothing is executed. |
| `kind`, `refs`, `config_deps`, `columns`, `statement` | structural | dataform, bigquery_sql | The loaded project agrees with [`fixtures/expectations/`](fixtures/expectations): the action's kind, each literal `ref()` among the tables it reads, each config dependency, and the output column names in order. |
| `expected` | executed | engine, bq_edge, bq_udf | `kumosql-eval` runs the query and the answer matches the independent expectation (below). |
| `evaluate` | executed | bq_edge (extended runs) | A case with no hand-written result evaluates. |
| `rewrite_exec:<variant>` | executed | engine, bq_edge, bq_udf | The rewrite pipeline runs on the query as written (`original`) and on four adapted variants that give the rules work (`subquery`, `cte`, `unused_cte`, `trivial_predicate`; the archived harness's set). A variant whose own result differs from the original's is excluded. When the text changes, both sides run, and the variant's own result is the expectation. |

Outcomes, each counted once per check:

| Outcome | Meaning |
| --- | --- |
| `pass` | The check held. |
| `handled (layout)`, `handled (semantic)` | A rewrite changed the text, KumoSQL trusted it, and the check of the change held. Layout-only changes (whitespace, comments, keyword case, by `layout_only_change`) are counted apart, so formatting is not mistaken for rewrite coverage. |
| `declined`, `declined (layout)`, `declined (semantic)` | The rewrite left the text unchanged (no suffix) or did not trust its change. A declined change that would have changed the result is noted as `caught` in the detail. |
| `excluded` | Outside the benchmark by an explicit rule: a JavaScript UDF, an operations script for `types`, a variant whose result differs, an SLT record for another engine, setup the harness does not replay. |
| `foreign_dialect` | The input was written for another engine and KumoSQL rejects it or GoogleSQL reads it differently. Not a KumoSQL failure. |
| `unsupported` | The input is valid by provenance (it ran on BigQuery or compiled in Dataform) or in scope, and KumoSQL declines to read, format, trace or evaluate it. |
| **`crash`** | KumoSQL panicked. |
| **`wrong`** | A KumoSQL answer disagrees with the independent expectation. |
| **`unsafe_acceptance`** | KumoSQL trusted a rewrite whose executed result, or a structural invariant, differs. |

Validity is presumed from provenance: a refusal of SQL that ran on BigQuery or compiled in Dataform is `unsupported`, and a refusal of SQLite's SQL is `foreign_dialect`. The last three outcomes are failures. Each must be listed in [`fixtures/adjudications.json`](fixtures/adjudications.json) by case ID and check, with a minimized example and a verdict: `kumosql_bug` keeps it a failure (known), while `dialect_difference` and `expectation_error` reclassify it. The offline test fails on a failure with no entry and on an entry that matches nothing.

### Independent expectations

No expectation is produced by the code under test:

- **engine:** the SQLite suite's own expected output, values or MD5 hashes, printed as the sqllogictest driver prints them (`I` truncates toward zero, `R` is `%.3f`, NULL is `NULL`, empty text is `(empty)`), with its sort modes. Setup tables are built from the `CREATE TABLE` and `INSERT ... VALUES` text by the harness, never by the evaluator.
- **bq_edge:** results worked out by hand from the tables and the GoogleSQL reference (`fixtures/expectations/bq-edge.json`), with result types.
- **bq_udf:** the expected outputs BigQuery Utils' tests assert, which Google runs on BigQuery. Numbers compare with a relative tolerance of 1e-9.
- **dataform, bigquery_sql:** expectations written by reading the SQLX and SQL (`fixtures/expectations/`).
- **rewrites:** the result of the same query before the rewrite. The rewrite cannot influence it, but the same evaluator runs both sides, so an evaluator bug that affects both equally would hide a difference. That is a differential check, not a proof. The archived evals used DuckDB the same way.

### Held-out cases

A group is held out when the first 8 bytes of `SHA-256("kumosql-regression-bench:" + group)` are 0 mod 5. The group is the whole project for Dataform, the file for BigQuery SQL, the UDF (all its tests) for BigQuery Utils, and the case for engine and edge cases. Held-out counts are reported apart. The `bench` example prints only IDs and outcomes for held-out cases unless `--show-held-out` is given.

**Status: tuned on test for the `refs` check.** The first run reported `refs` failures for the held-out `terashim-ga4` wildcard declaration and the held-out `basedosdados` file. They were read to adjudicate them, and the harness, not KumoSQL, was at fault: it looked for external tables among declared graph parents instead of every table read. The check was fixed before the baseline was recorded. No production code changed. Treat the splits as regression samples. The synthetic edge probes and their expectations were authored together before the split. During development, the expected IDs for the field predicate were corrected to include row 6, whose nested field is also `p`.

## Counts (offline sample)

Recorded in [`fixtures/baseline.json`](fixtures/baseline.json). The offline test requires the run to reproduce them exactly. After a reviewed change, rewrite them with `cargo run -p kumosql-regression-bench --example bench -- --bless`.

| Family | Cases (dev + held out) | Checks |
| --- | --- | --- |
| dataform | 24 + 4 | `parse` 23 pass; `format_reparse` 17 pass, 6 unsupported; `types` 17 pass, 6 excluded; `rewrite` 17 handled (layout), 6 declined; `kind` 28 pass; `refs` 17 pass; `config_deps` 2 pass; `columns` 17 pass |
| bigquery_sql | 2 + 1 | `parse`, `format_reparse`, `types`, `statement`, `refs`, `columns` 3 pass each; `rewrite` 3 handled (layout) |
| engine | 85 + 15 | `parse` and `expected` both pass 100. `rewrite_exec` handled 26 semantic and 140 layout changes and declined 334 semantic changes. |
| bq_edge | 48 + 8 | `parse` 56 pass, `expected` 55 pass and 1 adjudicated failure. `rewrite_exec` handled 59 semantic and 106 layout changes and declined 100 semantic changes. |
| bq_udf | 37 + 12 | `parse` 44 pass, `expected` 43 pass, 1 unsupported, 5 excluded. `rewrite_exec` handled 80 semantic and 6 layout changes and declined 129 semantic changes. |

The sample exposed no crash or unsafe acceptance. The default [admission policy](../../docs/equivalence-contract.md#admission-in-rust) declined 501 more semantic changes than the original baseline. Expected results and layout counts stayed the same. Of 459 development refusals, 407 were outside the permitted scope (143 also depended on external premises), 46 were unsupported and six were inconclusive. Use `--details` to inspect the reason codes. The held-out review used aggregate counts only. Agreement on sample rows cannot authorize a rewrite.

### Findings

- **ADJ-001.** The evaluator rejects `SELECT a, RANK() OVER (ORDER BY COUNT(*) DESC) FROM t GROUP BY a` and the grouped `QUALIFY` case `qualify-05`. The [GoogleSQL window evaluation rules](https://docs.cloud.google.com/bigquery/docs/reference/standard-sql/window-function-calls) put aggregation before window functions. [Issue #336](https://github.com/wojoe-444/KumoSQL-Rust/issues/336) tracks this gap. We have not run this example against live BigQuery.
- **`format_sql` declines `LOAD DATA ... FROM FILES`** (6 movielens operations): "formatting would change how the SQL parses". It refuses rather than changing the statement, so this is `unsupported`, not a failure.
- **`kumosql-eval` does not evaluate `POW` with a BIGNUMERIC argument** (`cw_round_half_even`): unsupported.
- **The real projects get only layout changes.** Their SQL holds none of the redundancy the cleanup rules remove; the archived eval saw the same. The executed families, mostly through adapted variants, exercise the semantic rules.
- Cases behind archived bugs pass here: a statement after a header comment longer than 600 characters (basedosdados), `${ref({schema: ..., name: ...})}` with a computed schema (movielens), a ref to a wildcard declaration with a computed database (terashim), `x & 1 << n` precedence (`getbit`), `EXTRACT(WEEK ...)` and `DAYOFWEEK` (`week_of_month`, `day_occurrence_of_month`), and STRUCT parameters (`linear_interpolate`).

## Extended runs

Extended runs read explicit local inputs and are bounded and resumable. Fetch the inputs yourself (for example a sparse checkout of a pinned commit from `sources.json`); the benchmark never fetches anything.

```sh
cargo run -p kumosql-regression-bench --example bench -- \
  --no-sample --slt /path/to/sqllogictest/test/select1.test --slt-stride 1 \
  --max-cases 400 --log select1.jsonl --json select1.json
# Run the same command again to continue: cases already in select1.jsonl are skipped.

cargo run -p kumosql-regression-bench --example bench -- \
  --no-sample --dataform snowplow-web=/path/to/dataform-data-models/web/bigquery \
  --edge /path/to/KumoSQL/tests/fixtures/bq_edge/cases.json --dev-only
```

- `--slt FILE` (repeatable) with `--slt-stride N`, `--slt-offset N` and `--slt-max N`; `--edge FILE`; `--dataform NAME=DIR`; `--sql NAME=DIR`. `--no-sample` drops the checked-in inputs.
- `--family F`, `--id ID` (repeatable, replay), `--dev-only`, `--held-out-only` and `--max-cases N` select cases.
- `--log FILE` appends a compact JSON array per completed case. A newline commits the entire case. A restart marks any partial tail as abandoned and reruns that case. The reader rejects malformed committed entries. Reuse a log only with the same inputs, IDs, settings and code revision. Use unique names for local sources. The log includes case IDs (which can contain relative file paths), outcomes and evidence labels. It omits free-form diagnostics. `--json FILE` writes counts and IDs of unadjudicated failures. `--details` can display parser or evaluator messages about the input. Use public or synthetic inputs.
- Projects without hand-written expectations get only the per-file checks. Edge cases without one get `evaluate` and the rewrite checks.

There are no live checks. A future comparison against BigQuery belongs with the caller-controlled `kumosql-bq` paths and their billing and read-only guards, outside this crate and outside default tests.

## Limits

- The sample is small: 31 of the 385 archived real-project files, 100 of SQLite's millions of SLT queries, 56 original edge cases, 49 of 807 UDF cases. Its counts measure regressions, not coverage of BigQuery.
- Real projects are not executed: `rewrite` is the verifier's verdict plus structural invariants. No column-level lineage edge is checked, only output column names and table reads.
- Executed checks run on the in-memory evaluator. It is an independent oracle only for `expected`; rewrite checks are differential, and row order is compared only when the query orders its result.
- The SQLite queries in the sample use integers only. GoogleSQL's `/` returns FLOAT64 where SQLite divides integers; printing an `I` column truncates both the same way here, but a deeper expression could differ, and that would be adjudicated as `dialect_difference`.
- `types` runs with no catalog, so source column types are unknown; it shows that inference completes and gives the output shape.
- Counts assume the default rewrite rules and no time-limit environment variables. Lineage runs without time limits.
- Local `--edge` inputs use only evaluation and rewrite comparisons. Their IDs are kept separate so a matching name cannot inherit a synthetic expectation or adjudication.
