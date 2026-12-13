# GoogleSQL type benchmark

Follow-ups cover [typed NULL arrays in the fixture reader](https://github.com/wojoe-444/KumoSQL-Rust/issues/343) and [generated PIVOT names](https://github.com/wojoe-444/KumoSQL-Rust/issues/344).

Does KumoSQL's public type inference (`kumosql::types::infer_query`, from `kumosql-types`) give each output column of a BigQuery query the type GoogleSQL gives it? The labels come from Google's compliance tests. Each test prints its query's result as a typed value, so the header names every output column and its type. Nothing runs the query. Inference receives only the SQL and the fixture's own schemas.

This is a fresh Rust baseline. The [historical Python benchmark](upstream/docs/evals/googlesql-types.md) and its SQLGlot row measured other implementations, other versions and a different case set. Do not compare those numbers with the ones below or merge them.

The benchmark is development tooling under `crates/kumosql-types/tests/googlesql_types/`. It adds no shipped code or dependency. The directory is excluded from the published `kumosql-types` package, and cargo strips the unversioned fixture-crate dev-dependency from the published manifest. It sends nothing over the network and writes files only where you point it.

## What is scored

| | |
| --- | --- |
| Fixtures | `googlesql/compliance/testdata/*.test` at `d82db99`, read through the development-only [`kumosql-googlesql-fixtures`](../crates/kumosql-googlesql-fixtures/README.md) crate. Apache-2.0. |
| Split | `Scheme::Types`, the historical rule: a file is held out when `int(sha256(stem), 16) % 4 == 0`. Development has 222 files and held-out has 63. |
| Cases | Fixture reasons `eligible_rows`, `nondeterministic` and `unsupported_encoding`. The last two leave cases out of value comparison for their values only. A type does not depend on values, so they count here, each reported under its own reason. |
| Excluded | Every other case of a scored file, counted by its reason: `non_bigquery_feature`, `non_bigquery_type`, `not_a_query`, `eligible_error`, `query_parameters`, `proto_or_enum`, `malformed`. Value-table results (`SELECT AS STRUCT` or `AS VALUE`) are also excluded, as `value_table_result`. No case leaves a denominator silently. |
| Inputs | The case's SQL and a catalog built only from the file's `[prepare_database]` blocks. Table schemas come from those blocks' printed rows, and functions from their `CREATE FUNCTION` statements. Value tables, unreadable tables and tables with an anonymous column are left out. The catalog is not marked complete. |
| Labels | Read after inference from the case's typed result header: position, arity, exact type, nested STRUCT fields and ARRAY elements. Empty and all-NULL results are scored from the header. |

`inference_never_sees_the_expected_output` deletes every expected result from a file and checks that the catalog and every answer stay the same.

### Outcomes

Each column gets exactly one outcome. Each query gets the outcome of its worst column.

| Column | Meaning |
| --- | --- |
| correct | Same type, including every nested field type and element. The compliance printer's `DOUBLE` is FLOAT64 and its `FLOAT` is FLOAT32. |
| incorrect | A different type, a STRUCT of a different width, or a result of a different width. A width mismatch makes every column of the query incorrect, so position is always checked. An untyped `NULL` given as a column type is incorrect. |
| unknown | No type, or an incomplete one (`ARRAY<?>`) that does not contradict the label. |
| unverifiable | The label is a bare `ARRAY<>` that no value resolved, and the answer is some ARRAY. The label cannot confirm it, so it is never counted as correct. A non-ARRAY answer to such a label is incorrect. |
| unsupported | The system declined, through a parse error, "not a query", too deep, or an unknown result width. |
| failed | The system crashed (a panic or an unexpected exception), or an external run gave no answer. |

A query is failed, else unsupported, else incorrect if any column is, else correct if every column is, else unknown. Claimed columns are the correct, incorrect and unverifiable ones. A guess therefore never adds coverage unless it is right. `a_wrong_guess_is_incorrect_not_coverage` runs a system that answers unknown for one column against one that guesses a wrong type there. The guess adds one claim and one incorrect column, adds no correct column, and the guard refuses it.

Names are reported separately and never change a type verdict. Each column's name, and the names of its nested STRUCT fields where the shapes line up, are `match`, `case_only` (GoogleSQL names are case-insensitive), `mismatch` or `not_checked`.

### Slices

Results are reported in total and by split, fixture reason, family, file (with its SHA-256) and focus tag. The family of a file is its stem up to the first underscore, so `analytic_rank` is `analytic`.

Focus tags are documented heuristics in `tags.rs`. They select slices and never change a verdict. A column can carry several tags.

| Tag | Rule |
| --- | --- |
| `overload` | The SQL calls a function whose result type depends on its arguments (`SUM`, `AVG`, `ROUND`, `GREATEST`, `CONCAT`, `DATE_ADD`, `LAG`, ...). |
| `implicit_coercion` | A set operation, `CASE`, `IF`, `COALESCE`, `IFNULL`, `NULLIF`, `GREATEST`, `LEAST`, `IN`, `BETWEEN`, or an array literal. |
| `typed_null` | A column whose every printed value is NULL, or SQL with `CAST(NULL AS ...)`. |
| `mixed_numeric` | Two or more of INT64, FLOAT64 (including float literals), NUMERIC and BIGNUMERIC named in the SQL. |
| `numeric_boundary` | A literal of 18 or more digits, an exponent of 30 or more, or an `'inf'` or `'nan'` string. |
| `empty_result`, `nested`, `partial_label`, `set_operation` | Zero rows; an ARRAY or STRUCT label; a bare `ARRAY<>` label; `UNION`, `INTERSECT` or `EXCEPT ALL/DISTINCT`. |

## Results

`kumosql-types 0.3.0`, fixtures `d82db99`, scorer version 1, measured 2026-12-12. The machine-readable records are in `crates/kumosql-types/tests/googlesql_types/baseline/`.

### Development split

`dev.json` holds every slice, every file with its hash, every incorrect column, and one outcome string per case (`"numeric/sum_numeric": "C"`, one letter per column in position order).

| | Queries | Correct | Incorrect | Unknown | Unsupported | Failed |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Queries | 3,866 | 3,701 | 0 | 117 | 48 | 0 |

| Columns | Total | Correct | Incorrect | Unknown | Unverifiable | Unsupported | Failed |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| All | 9,420 | 9,074 | 0 | 164 | 85 | 97 | 0 |
| `eligible_rows` | 8,310 | 7,985 | 0 | 162 | 73 | 90 | 0 |
| `nondeterministic` | 464 | 443 | 0 | 2 | 12 | 7 | 0 |
| `unsupported_encoding` | 646 | 646 | 0 | 0 | 0 | 0 | 0 |
| `overload` | 3,542 | 3,486 | 0 | 11 | 32 | 13 | 0 |
| `implicit_coercion` | 4,456 | 4,389 | 0 | 19 | 12 | 36 | 0 |
| `typed_null` | 1,123 | 1,005 | 0 | 11 | 81 | 26 | 0 |
| `mixed_numeric` | 52 | 51 | 0 | 0 | 1 | 0 | 0 |
| `numeric_boundary` | 79 | 79 | 0 | 0 | 0 | 0 | 0 |
| `empty_result` | 296 | 296 | 0 | 0 | 0 | 0 | 0 |
| `nested` | 702 | 567 | 0 | 42 | 85 | 8 | 0 |
| `partial_label` | 92 | 0 | 0 | 6 | 85 | 1 | 0 |
| `set_operation` | 2,046 | 2,039 | 0 | 2 | 3 | 2 | 0 |

Of the 9,420 column names, 9,258 match, 8 differ only in case and 26 differ. The other 128 were not compared. All 34 differences are in `pivot`. KumoSQL names a PIVOT column `pivot_sum__100` where GoogleSQL prints `pivot_sum_100`, and it keeps `TRUE` as written in `cs_yx_TRUE` where GoogleSQL prints `cs_yx_true`.

Of the 48 unsupported queries, 44 are parse errors. The most common is `expected ')', found '.'` (12). Constructors written with `NEW` account for 5. The other 4 have a result width the checker does not fix. Excluded development cases: 3,304 `non_bigquery_feature`, 724 `non_bigquery_type`, 712 `not_a_query`, 288 `eligible_error`, 195 `query_parameters`, 171 `proto_or_enum`, 2 `value_table_result` and 1 `malformed`.

### Held-out split

The table records the first KumoSQL-Rust measurement on 2026-12-12, after the benchmark code was frozen. That run printed only aggregate counts and opened no individual held-out case. Later that day, work on #311 exposed some held-out SQL. **Subsequent Rust runs count as tuned on test** under the [held-out rules](#held-out-discipline). The Python checker's measurement on 2026-10-05 (`Scheme::Types.exposure()`) applies to a separate implementation.

| Held-out columns | Total | Correct | Incorrect | Unknown | Unverifiable | Unsupported | Failed |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| All (1,272 queries) | 2,357 | 2,072 | 0 | 229 | 20 | 36 | 0 |
| Without the 13 cases whose SQL also appears in a development file | 2,324 | 2,039 | 0 | 229 | 20 | 36 | 0 |
| Also without `timestamp_with_default_time_zone{,_2}`, split apart from each other | 2,316 | 2,031 | 0 | 229 | 20 | 36 | 0 |

Held-out queries: 1,008 correct, 0 incorrect, 242 unknown, 22 unsupported and 0 failed. `heldout.json` stores these slices, the counts by reason and tag, and each held-out case's outcome string under the first 16 hex digits of `sha256("kumosql-types-heldout:" + id)`. It lists no case names, files or wrong columns. The guard still catches any changed held-out column without naming it.

### SQLGlot 30.21.0 on the same development cases

The comparison is optional and pinned. It covers the same 3,866 cases, with the same catalog per file, scored by the same code. `sqlglot-dev.json` holds SQLGlot's outcome strings, slices, exceptions and type texts it could not map, plus the agreement with KumoSQL.

| Columns | Total | Correct | Incorrect | Unknown | Unverifiable | Unsupported | Failed |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| SQLGlot 30.21.0 | 9,420 | 7,668 | 441 | 747 | 63 | 500 | 1 |
| KumoSQL-Rust 0.3.0 | 9,420 | 9,074 | 0 | 164 | 85 | 97 | 0 |

SQLGlot queries: 3,044 correct, 205 incorrect, 468 unknown, 148 unsupported and 1 failed.

How SQLGlot's answers are read:

- `qualify` then `annotate_types` run in the BigQuery dialect over the catalog. Columns that are not fully known are `UNKNOWN`.
- Table keys in this fixture catalog are lower case to match how `qualify` normalizes unquoted names in the pinned run. A file with two tables that differ only in case is refused. This convention does not establish case sensitivity for a caller's BigQuery dataset.
- A `ParseError`, `TokenError` or `OptimizeError` is unsupported. Any other exception is failed.
- An unexpanded `*` is an unknown width.
- Type texts are read with `GType::parse`. The 12 columns that SQLGlot typed as `ARRAY<NULL>`, a bare `STRUCT`, or a STRUCT with a `NULL` field are scored unknown and listed under `unmapped_type_texts`.

Exceptions recorded: `ParseError` 127, `OptimizeError` 15 and one statement that is not a query, all unsupported, plus one `AssertionError` in `qualify` on a nested aggregate-UDF call, scored failed.

SQLGlot names anonymous columns `_col_N`, so 4,921 of its column names differ from the header. Names are reported separately and do not affect its type score.

**Disagreements.** On 431 columns, both systems claimed a type and the verdicts differ. Each is settled by the fixture label, and KumoSQL matches the fixture on all 431. SQLGlot is right where KumoSQL is unknown or unsupported on 15 columns. Where both are correct (7,653) or both unknown (153), they agree. The groups, with the documented BigQuery behaviour, are:

| Columns | Fixture | SQLGlot | BigQuery reference |
| ---: | --- | --- | --- |
| 346 | the header's width | a different width | `UNION ALL CORRESPONDING`, `BY NAME`, `FULL`/`LEFT` modes and nested set operations match columns by name and can add or drop columns ([set operators](https://cloud.google.com/bigquery/docs/reference/standard-sql/query-syntax#set_operators)). SQLGlot keeps the left input's width. |
| 54 | `STRING`, `INT64`, `DATE` or `BOOL` at a position | the type of another column | Output column order of `SELECT *` over tables and joins, `UNPIVOT`, `UNNEST ... WITH OFFSET` and pipe operators ([query syntax](https://cloud.google.com/bigquery/docs/reference/standard-sql/query-syntax)), and `LPAD`, `RPAD` or `REPEAT` with NULL arguments, which return STRING. |
| 5 | `FLOAT64` | `INT64` | `PERCENTILE_CONT` returns FLOAT64 for INT64 input. |
| 7 | `NUMERIC`, `BIGNUMERIC` and their arrays | `FLOAT64` | `ARRAY_AGG` and analytic `ARRAY_AGG` keep the element type. |
| 11 | `DATETIME`, `TIME`, `TIMESTAMP` | `INT64`, `DATE`, `TIMESTAMP`, `INTERVAL` | `EXTRACT(DATETIME FROM ts)` is DATETIME, `DATETIME + INTERVAL` is DATETIME, `TIMESTAMP + INTERVAL` is TIMESTAMP, and `SAFE_CAST(... AS TIME FORMAT ...)` is TIME ([datetime](https://cloud.google.com/bigquery/docs/reference/standard-sql/datetime_functions), [interval arithmetic](https://cloud.google.com/bigquery/docs/reference/standard-sql/operators#datetime_subtraction)). |
| 8 | `ARRAY<STRUCT<...>>`, `BYTES`, `INTERVAL`, `STRUCT<DOUBLE, DOUBLE>`, `INT64` | `ARRAY<INT64>`, `STRING`, `FLOAT64`, `STRUCT<FLOAT64, INT64>`, `BYTES` | `ARRAY_AGG` and `ARRAY` over a multi-column subquery give arrays of structs, `b'' \|\| b''` is BYTES, `INTERVAL * FLOAT64` is INTERVAL, and a `CASE` over structs coerces each field to the supertype. See `disagreements_by_kind` in `sqlglot-dev.json` for an example of each group. |

A first run keyed the catalog by the fixtures' mixed-case table names, and `qualify` then could not resolve 1,412 queries. Lower-case keys fix that. Any SQLGlot comparison must use them to be like for like.

## Guards

- **Offline smoke**, in the default `cargo test`: the 10 sample files (all development under every scheme) are scored and compared with `baseline/sample.json`. Currently 70 queries and 98 columns: 96 correct, and 2 unsupported from one `proto_extensions` query. 62 cases are excluded.
- **Baseline guard**, offline and in `full_dev`: compares the outcome strings column by column with the record. It fails on any new incorrect column, any column that was correct and is not, any case that disappears or appears, a changed width, or fixture files whose digest differs. Improvements (unknown to correct, for example) pass and are reported. Refresh the baseline to keep them.
- **Controls**: `a_wrong_guess_is_incorrect_not_coverage`, `a_lost_correct_column_and_a_dropped_case_are_detected`, `width_and_position_are_checked`, `comparison_rules` (nested fields, arrays, field names, `FLOAT` versus `DOUBLE`, untyped NULL), `inference_never_sees_the_expected_output`, and `sqlglot_bridge_scores_the_same_cases_with_exceptions_visible`.
- `full_dev` and `full_heldout` also require 0 failed queries, and `full_dev` requires every focus tag to have columns.

## Running

Every opt-in run reads an explicit local checkout. See [the fixture crate](../crates/kumosql-googlesql-fixtures/README.md#refreshing-the-checkout) for how to fetch it. The loader refuses any file that differs from the manifest. Results are written only when `KUMOSQL_TYPES_BENCH_OUT` names a directory.

```sh
# Offline: sample smoke test and controls (part of the default workspace tests).
cargo test -p kumosql-types --test googlesql_types

# Development split: prints every slice and wrong column, checks the guard.
KUMOSQL_GOOGLESQL_CHECKOUT=/path/to/googlesql \
  cargo test -p kumosql-types --test googlesql_types -- --ignored full_dev --nocapture

# Replay development cases with their catalog, answers and verdicts. Without a checkout, replays sample cases.
KUMOSQL_GOOGLESQL_CHECKOUT=/path/to/googlesql KUMOSQL_TYPES_BENCH_CASES=numeric/sum_numeric,pivot/pivot_sum_avg \
  cargo test -p kumosql-types --test googlesql_types -- --ignored replay --nocapture

# Held-out split: aggregate counts only, compared with the hashed record.
KUMOSQL_GOOGLESQL_CHECKOUT=/path/to/googlesql KUMOSQL_TYPES_BENCH_HELDOUT=aggregate \
  cargo test -p kumosql-types --test googlesql_types -- --ignored full_heldout --nocapture
```

The pinned SQLGlot comparison needs [uv](https://docs.astral.sh/uv/). `uv` installs `sqlglot==30.21.0` into its own isolated environment and cache, from the script's inline metadata. The script refuses any other version. It reads the export and writes only the output path it is given:

```sh
export KUMOSQL_GOOGLESQL_CHECKOUT=/path/to/googlesql KUMOSQL_TYPES_BENCH_OUT=/tmp/types-bench
cargo test -p kumosql-types --test googlesql_types -- --ignored sqlglot_export --nocapture
uv run --isolated --python 3.12 crates/kumosql-types/tests/googlesql_types/sqlglot_types.py \
  /tmp/types-bench/sqlglot-inputs.json /tmp/types-bench/sqlglot-results.json
KUMOSQL_TYPES_SQLGLOT_RESULTS=/tmp/types-bench/sqlglot-results.json \
  cargo test -p kumosql-types --test googlesql_types -- --ignored sqlglot_score --nocapture
```

`sqlglot_score` fails if the pinned run's per-case outcomes differ from `sqlglot-dev.json`. It writes the full disagreement list to `sqlglot-disagreements.json` in the output directory. That list is not committed.

### Refreshing a baseline

Run the same command with `KUMOSQL_TYPES_BENCH_OUT=<dir>`, read the guard's report, and copy `<dir>/sample.json`, `dev.json` or `sqlglot-dev.json` over the file in `baseline/`. Update the tables above in the same change. Bump `SCORER_VERSION` in `bench.rs` when a scoring rule changes, which invalidates every record. A record never moves to cover a new incorrect column. Fix the cause, or state why the label is wrong.

## Held-out discipline

On 2026-12-12, while scoping the [signature study](../experiments/googlesql-signatures/README.md), the investigator listed fixture names and printed about 40 lines of SQL from `arithmetic_functions.test` without expected results. The study scored only development fixtures. This exposure changes the status of future Rust measurements to *tuned on test*. The original counts and hashed baseline above are unchanged.

1. Develop against the development split only. `full_heldout` prints counts and never case names. `replay` refuses a held-out case ID by its file stem, before reading anything, unless `KUMOSQL_TYPES_BENCH_HELDOUT=tuned-on-test` is set.
2. The 2026-12-12 measurement is the first aggregate Rust result on this split. The files are public, the earlier Python work examined them and some SQL overlaps the development split. Interpret the result with those limitations.
3. Opening any held-out case, or changing inference after a held-out failure, makes the split *tuned on test* for KumoSQL-Rust. Record the date and what was seen in this section, and say so wherever the held-out score is quoted.
4. Report the held-out score with and without the shared-SQL cases and the files split apart, as the table does.

## Findings and limits

- **Typed NULL arrays drop their type in the reader.** A value printed `ARRAY<ARRAY<STRING>>(NULL)` carries its type, but `kumosql-googlesql-fixtures` reads it as a plain NULL, so an all-NULL ARRAY column keeps a bare `ARRAY<>` label. 85 of the 92 partial development labels come from this. They are scored unverifiable or unknown, never correct. A fix belongs in the fixture crate.
- **PIVOT output names** differ from GoogleSQL in 34 development columns (see above). The types are right.
- **The case set is the fixture crate's BigQuery subset.** The historical page's headline also scored queries that need non-BigQuery features (3,304 development cases here) and filtered by label type. The two are not comparable.
- **Unknown is allowed.** A system that answers unknown everywhere has 0 incorrect. The correct count and the guard against lost correct columns are what keep coverage from falling.
- **Labels are GoogleSQL's reference printer, not BigQuery.** The BigQuery subset narrows the gap but does not close it.
- **Families and tags are heuristics.** Families come from file names and tags from text patterns. They describe slices, not facts about the queries.
- **The catalog is the fixture's own tables.** A table a file does not create is unknown, never a finding.
