# BigQuery-to-DuckDB translation against GoogleSQL expected results

This check measures the shipped Rust DuckDB backend (`kumosql-duckdb`) on the pinned GoogleSQL compliance tests. Each query in scope goes through the same path a caller uses: `translate_sql` (the strict allowlist), then `DuckDb::open` on a read-only database file, then `DuckDb::run`. The rows that come back are compared with the typed rows Google's reference implementation printed.

The archived [expected-results eval](upstream/docs/evals/googlesql-expected-results.md) measured a different system, the Python sqlglot layer. Its numbers are not a baseline for this backend. The Rust figures below are new and kept separate. They are also separate from the native evaluator's score (#306): the two share case IDs and fixtures, never scores.

The check is development-only. It lives in `crates/kumosql-duckdb/tests/googlesql_expected_results/`. It changes nothing in the backend, adds no shipped executable and no default dependency, and uses no network.

## Running it

```sh
# Offline, part of the default workspace tests: the checked-in sample, the table loader,
# the comparator and its negative controls. No DuckDB needed.
cargo test -p kumosql-duckdb --test googlesql_expected_results

# The same command also runs the engine tests on the sample when a DuckDB program is available.
# Without one they print "SKIPPED: no duckdb command-line program".
KUMOSQL_TEST_DUCKDB=/path/to/duckdb cargo test -p kumosql-duckdb --test googlesql_expected_results

# The full benchmark, opt-in. Writes only the paths it is given.
KUMOSQL_GOOGLESQL_CHECKOUT=/path/to/googlesql \
KUMOSQL_TEST_DUCKDB=/path/to/duckdb \
KUMOSQL_DUCKDB_JOBS=2 \
KUMOSQL_DUCKDB_REPORT=report.json KUMOSQL_DUCKDB_CASES=cases.tsv \
  cargo test -p kumosql-duckdb --test googlesql_expected_results full_benchmark -- --ignored --nocapture
```

`KUMOSQL_GOOGLESQL_CHECKOUT` is a local checkout of google/googlesql at the pin, verified file by file (see the [fixture crate](../crates/kumosql-googlesql-fixtures/README.md) for how to fetch one). Without `KUMOSQL_TEST_DUCKDB` the tests look for `duckdb` on `PATH`. The full run without a DuckDB program reports translation coverage only and says the engine part was skipped. `KUMOSQL_DUCKDB_JOBS` is 1 or 2 (default 1). Each job runs one DuckDB process at a time. `KUMOSQL_DUCKDB_MAX_FILES` bounds a partial run.

DuckDB is never downloaded by a build or a test. For the measurements below, the official Windows CLI zip was taken from the [DuckDB GitHub release](https://github.com/duckdb/duckdb/releases), checked against the SHA-256 digest GitHub publishes for the asset, and unpacked into a private development folder that is not on `PATH`. Its Authenticode signature is the DuckDB Foundation's.

## What runs where

1. **Inputs.** Each file's `[prepare_database]` tables are read from their printed rows by the fixture crate. The test writes `CREATE TABLE` and `INSERT` text from those typed values (`load.rs`), never by running the fixture's setup SQL and never through the translator. Strings that are not printable ASCII are written from their UTF-8 bytes in hex, so no escape rule can change them. The DuckDB program runs that script in write mode on a scratch file. That is test setup, outside the scored path. A table with a type DuckDB cannot hold exactly (BIGNUMERIC, RANGE, PROTO, ...) is not loaded, and cases that name it are excluded as `input_not_loadable`.
2. **Scored path.** `translate_sql(case.sql)`. A refusal is recorded. Otherwise `DuckDb::open(file, cli, 20 s)` and `DuckDb::run(translated, 10 000 rows)`. The backend's own containment applies unchanged: database opened `-readonly`, `enable_external_access=false`, extension install and autoload off, configuration locked, a private working folder and home, a time limit, output read line by line with a size cap. Session settings are the backend's: `TimeZone='UTC'` and BigQuery's NULL order.
3. **Compare** (`compare.rs`), described below.
4. **Localise** (`diag.rs`), only when the rows differ. See [Localising a mismatch](#localising-a-mismatch).

## Scope

The scheme is `expected_results` (one file in five held out by the SHA-1 of its stem), the archived translation scorer's split. Every case is counted once, in scope or under one exclusion reason. A case is in scope when the fixture classifier says `eligible_rows` or `eligible_error` and none of these apply, checked in this order:

| Exclusion | Why |
| --- | --- |
| the classifier's reasons | non-BigQuery features, types, protos, parameters, nondeterminism, raw encodings, not a query, malformed |
| `uses_prepared_object` | the query calls a function or graph a preparation block creates |
| `own_time_zone` | the file or case sets `default_time_zone`; the backend always runs in UTC |
| `reads_non_bigquery_table` | the query names a fixture table with a column type BigQuery lacks (a flag in the fixture crate, an exclusion here, as in the archived scorer) |
| `reads_unreadable_table` | the query names a table whose printed rows could not be read |
| `input_not_loadable` | the query names a table this loader cannot hold exactly in DuckDB |

## Outcomes

| Outcome | Stage | Meaning |
| --- | --- | --- |
| `agree` | | the rows and types match under the rules below |
| `refused` | translation | `translate_sql` refused the query by name. A refusal is the backend working as designed |
| `engine_error` | execution | DuckDB rejected the translated text or failed while running it |
| `timeout` | execution | the backend's time limit stopped the run |
| `conversion_loss` | decoding | a value came back in a form that cannot be read exactly (a DECIMAL inside a nested value is a JSON number, a nested BYTES value is DuckDB text) |
| `not_compared` | | the comparator does not read the result (a value table, a row-limit overflow, a type it does not model) |
| `oracle_time_zone` | oracle | the rows differ in UTC and agree in America/Los_Angeles, the compliance driver's default zone. BigQuery's default is UTC, so this is a dialect difference of the oracle, **never** a BigQuery counterexample, and never counted as wrong |
| **`wrong`** | translation, execution or decoding | the translation ran and returned other rows or another type family |
| `error_refused` | translation | the reference raises an error; the translation is refused |
| `error_raised` | execution | the reference raises an error; DuckDB raises one too |
| `missed_error` | execution | the reference raises an error; DuckDB returned rows |

## Comparison rules

- **Schema.** The column count must match. Each DuckDB column type must be in the expected type's family: INT64 ↔ BIGINT, DOUBLE ↔ DOUBLE, NUMERIC ↔ DECIMAL, STRING ↔ VARCHAR, BYTES ↔ BLOB, DATETIME ↔ TIMESTAMP, TIMESTAMP ↔ TIMESTAMP WITH TIME ZONE, DATE, TIME, INTERVAL, BOOL, arrays and structs recursively. A FLOAT or DECIMAL where DOUBLE is expected is a type mismatch. This is checked on empty results too. Column names are not compared.
- **Rows.** `known order` results compare as lists. Other results compare as bags: each expected row needs its own actual row, so a lost or extra duplicate is a mismatch. Arrays inside values follow their own order marker.
- **Values.** Exact by type: integers, decimals (normalised text), strings, bytes, dates, times and datetimes to the microsecond, timestamps as instants, intervals as (months, days, microseconds). DOUBLE is equal within 4 units in the last place (the compliance `FloatMargin::UlpMargin(4)`). NaN equals NaN and `-0.0` equals `0.0`.
- **Forms.** The backend promises INT64 as a JSON number (text only beyond 64 bits), BOOL as a boolean, DOUBLE as a number or `"NaN"`/`"Infinity"`/`"-Infinity"`, BYTES as base64, timestamps in UTC as `...Z`, and the rest as text. A value in another form is `conversion_loss`, not a match.
- **Allowances.** These are compliance-only and are counted per case, never applied silently. They are not part of the stricter [equivalence contract](equivalence-contract.md).
  - `null_array_as_empty`: BigQuery returns a NULL array as an empty one.
  - `narrower_integer`, `wider_integer`: a DuckDB integer type other than BIGINT for INT64 (`HUGEINT` from `SUM` is the common one). The values compare exactly. Overflow behaviour may differ and is not measured here.
  - `decimal_for_bignumeric`: a DECIMAL for a BIGNUMERIC result whose values compare exactly.
  - `nested_decimal_as_json_number`: a NUMERIC inside a STRUCT or ARRAY whose JSON number reads back as the same decimal.

The default tests check the comparator on real expected rows with a simulated perfect backend, and its negative controls: a lost duplicate, a duplicate that replaces another row, a known order reversed, the wrong type on an empty result (DOUBLE and DECIMAL for INT64), a wrong NULL each way, NaN, the 4-ULP margin and one ULP past it, a value in an unpromised form, and the NULL-array allowance.

## Localising a mismatch

A `wrong` result keeps its default verdict. Diagnostic re-runs only add where it most likely comes from. Each re-run uses the shipped program arguments and the shipped session script. It adds at most two settings just before `SET lock_configuration=true;` and changes nothing else, so containment is the same.

1. **`text_decode`**: the same run with every scalar read as DuckDB's own text by the comparator, an independent decoder. If that agrees, the stage is `decoding`.
2. **`same`**: the shipped configuration reproduced. It must return exactly the shipped rows before any changed configuration is believed. Otherwise the result is `unlocalised`.
3. **`driver_time_zone`**: `SET TimeZone='America/Los_Angeles'`. If that agrees, the outcome is `oracle_time_zone`.
4. **`optimizer_off`**: `PRAGMA disable_optimizer` and one thread. If that agrees, the stage is `execution` (optimizer suspected). The default result is still counted as wrong.
5. Otherwise the stage is `translation`: DuckDB ran the translated text faithfully and it means something else.

The engine tests show each path on real runs: a deliberately faulty translation (`SELECT DISTINCT` around a result with duplicate rows, and a lost row) is `wrong` at `translation` while the unmutated text still agrees; a decoder fault (a date one day off) is `wrong` at `decoding`; a query whose answer depends on the session zone is `oracle_time_zone` against the driver's answer and `agree` against BigQuery's. They also check that the database file is byte-for-byte unchanged after a run, and that file reads and `COPY` fail even when handed to the engine directly.

## Comparison with native execution

[Issue #345](https://github.com/wojoe-444/KumoSQL-Rust/issues/345) tracks translation errors, missed errors and version differences.

Joining the 1,151 executed case IDs in [the translation results](googlesql-duckdb-translation-cases.tsv) to the native scorer's JSON report (#306, evaluator at `56d8921`) found all 1,151 in the native scoring population. Both comparisons use the same pinned fixture values. The scorers have different allowances and different historical splits.

| DuckDB 1.5.6 result | Cases | Native match | Native disagreement | Native refusal | Other native outcome |
| --- | ---: | ---: | ---: | ---: | ---: |
| Agrees with expected rows | 999 | 923 | 1 | 65 | 10 |
| Wrong rows or schema | 20 | 12 | 4 | 4 | 0 |
| Returned rows for an expected error | 22 | 13 | 3 | 6 | 0 |

The ten other native outcomes in the first row are six NULL-array-element divergences and four undetermined results. The table focuses on these three translation outcomes and omits 110 other executions. To reproduce it, match `case_id` to `cases[].id` in the conformance report. Group by `duckdb_1_5_6` and native `outcome`, counting `exact`, `exact_error` and `exact_ulp` as native matches. A disagreement by both engines does not establish that they made the same error.

## First Rust measurement (2026-12-12)

The run used google/googlesql at `d82db99a923a46571f543a13899dc791a7b6f743`, with all 285 files verified and `HEAD` at the pin. KumoSQL-Rust was at `fccc096` plus this check. The engine was DuckDB `v1.5.6 (Variegata) 069cc9f9b5` on Windows x86-64 with the backend's own session settings, a 20 s query limit, 10,000 rows and two jobs (two DuckDB processes at most at once). The full run took 131 s. It is the first look at these files by the Rust backend. Under the `expected_results` scheme the held-out files are already tuned on test from the Python work (see the fixture crate's [splits](../crates/kumosql-googlesql-fixtures/README.md#splits-and-exposure)), so the held-out figures below are not an unseen estimate. No backend change was made from them. Only development-split mismatches were examined in detail and minimised. Held-out mismatches are reported by ID and count only.

All 12,062 cases are counted. 8,346 are excluded and 3,716 are in scope:

| Excluded | Cases |
| --- | ---: |
| `non_bigquery_feature` | 4,252 |
| `non_bigquery_type` | 1,113 |
| `reads_non_bigquery_table` | 889 |
| `not_a_query` | 719 |
| `unsupported_encoding` | 323 |
| `query_parameters` | 266 |
| `nondeterministic` | 243 |
| `input_not_loadable` | 224 |
| `proto_or_enum` | 207 |
| `uses_prepared_object` | 71 |
| `own_time_zone` | 38 |
| `malformed` | 1 |

`input_not_loadable` covers tables with BIGNUMERIC (31 tables), RANGE (38), PROTO (27), JSON, UUID or ENUM columns, value tables, and the column collations of `collation.test`, which the printed rows do not carry.

| Split (expected_results) | In scope | Agree | Refused | Engine error | Timeout | Conversion loss | Not compared | Oracle time zone | **Wrong** | Error refused | Error raised | Missed error |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Development | 2,528 | 694 | 1,554 | 43 | 0 | 1 | 0 | 2 | **13** | 200 | 8 | 13 |
| Held out (tuned on test) | 1,188 | 305 | 719 | 32 | 0 | 2 | 0 | 3 | **7** | 92 | 19 | 9 |
| All | 3,716 | 999 | 2,273 | 75 | 0 | 3 | 0 | 5 | **20** | 292 | 27 | 22 |

Of the 1,151 queries the engine ran, 999 agree. All 20 wrong results localise to `translation`. None localise to decoding, and none agree with the optimizer off. Allowances were used by 239 cases (`narrower_integer`, mostly `INTEGER` literals), 91 (`wider_integer`, `HUGEINT` sums) and 1 (`nested_decimal_as_json_number`).

**Overlap.** None of the 18 held-out cases whose SQL also appears in a development file is in scope (all are `own_time_zone` or otherwise excluded), so the held-out row is the same with and without them. The related files split apart are `analytic_sum`/`_2`, `groupby_queries`/`_2` and `timestamp_with_default_time_zone`/`_2`. Against the native evaluator's `conformance` split (#306), the in-scope cases fall as follows:

| expected_results / conformance | In scope | Agree | Refused | Wrong |
| --- | ---: | ---: | ---: | ---: |
| dev / dev | 1,789 | 449 | 1,158 | 5 |
| dev / held out | 739 | 245 | 396 | 8 |
| held out / dev | 981 | 227 | 610 | 7 |
| held out / held out | 207 | 78 | 109 | 0 |

[`googlesql-duckdb-translation-cases.tsv`](googlesql-duckdb-translation-cases.tsv) lists every case the engine ran by ID, with both splits and the outcome on both DuckDB versions, for case-level comparison with the native evaluator. The scores stay separate. Refusals are not listed because the translation-only run reproduces them offline.

### Wrong results

Development split. Each item is the reference's printed answer against what the shipped path returned. Each is a difference from the GoogleSQL reference, not a BigQuery counterexample.

| Case(s) | What differs | Minimised |
| --- | --- | --- |
| `numeric_aggregation_queries/numeric_avg_{null,one,all,all_filtered_null,all_filtered_none,overflow_1,overflow_2}` | `AVG` of NUMERIC returns DOUBLE; the reference returns NUMERIC | yes |
| `analytic_any_value/analytic_any_value_numeric` | a float literal in a `UNION ALL` with a NUMERIC column makes the column DOUBLE; GoogleSQL coerces the literal to NUMERIC | yes |
| `arithmetic_functions/arithmetic_functions_14_safe_divide` | `SAFE_DIVIDE(1e300, 1e-300)` returns `Infinity`; the reference returns NULL on overflow | yes |
| `group_by_all/group_by_all_no_agg_no_grouping_keys_regression_test` | `GROUP BY ALL` with no grouping keys returns one row per input row; the reference returns one row | yes |
| `join_queries/double_key_inner_join`, `double_key_left_join` | DuckDB joins NaN keys to each other; GoogleSQL does not | yes |
| `interval/analytic_moving_avg` | `AVG` of INTERVAL over a window rounds the microseconds differently (`...596335` against `...596333`) | no (interval literals are refused) |

Held out (IDs only): `analytic_stat_aggregation/analytic_stats_single_column_moving_window_numeric`, `cast_function/cast_large_numeric_succeeds`, `stat_aggregation/{stddev_samp,stddev_pop,var_samp,var_pop}_numeric_high_prec_values`, `strings/diff_strings_and_bytes_0`.

The minimised cases are engine tests (`engine_minimised_known_mismatches_keep_their_verdict`). They pin today's verdict. When the backend refuses or fixes a construct, the test fails, and its row should then be updated to `refused` or `agree`. A refusal is a backend change and is out of scope here.

### Other outcomes

- **Missed errors (22).** The reference raises an error and DuckDB returns rows. Some of these are run-time errors BigQuery also raises: `INT64` overflow in `SUM(DISTINCT ...)` (DuckDB widens to HUGEINT), NUMERIC `SUM` overflow (DuckDB's DECIMAL(38) is wider), a timestamp string with more than 9 fraction digits, `STRING_AGG` with a NULL delimiter, and invalid UTF-8 and string-function arguments in held-out files. Others are analyzer errors of the reference (`1 + NULL`, `NOT NULL`: "operands cannot be literal NULL"). These are not wrong rows, but a counterexample search on such data would report a result BigQuery rejects. Like the archived scorer's 18, they are open.
- **Oracle time zone (5).** `analytic_lag/lag_timestamp_default_expression` and `analytic_lead/lead_timestamp_default_expression` (development), and three held-out cast cases. Each reads zone-less timestamp text, which the reference reads in America/Los_Angeles and BigQuery in UTC. The backend agrees with the driver's answer once the session zone is the driver's. These are never counted as wrong.
- **Conversion loss (3).** `type_queries/type_42` returns a BYTES value inside a STRUCT as DuckDB text, not base64. The two held-out cases are `cast_function/cast_array_with_large_floating_point` and `value_table_queries/value_table_source_struct_self`.
- **Engine errors (75).** DuckDB rejected the translated text or failed: functions without a DuckDB overload for the argument types, DECIMAL(38) overflow, division by zero in a subquery of an `IF` or `CASE` branch the reference never evaluates (`conditional_evaluation/*_subquery_*`), leap seconds (`23:59:60`), and `FROM t, t.arr` translated as a table path (`unnest_queries/unnest_null_array_via_cross_apply`), which the translator should refuse. Each fails safely: no rows come back.

### DuckDB 2.0.1

The same full run on DuckDB `v2.0.1 (Cyanoptera) 8d78114e90`, the official Windows release checked the same way, took 162 s. In-scope counts are unchanged. Agree 989, **wrong 32**, engine error 73, missed error 20, error raised 29, conversion loss 3, oracle time zone 5. Differences from 1.5.6:

- 14 development cases (`constant_queries/constant_1`, `case_statement_queries/case_statement_8`, `except_intersect_queries/except_intersect_21` to `_32`) go from agree to **wrong**. A column that is only an untyped `NULL` now has DuckDB type `"NULL"` where GoogleSQL types it INT64 (1.5.6 said INTEGER). The values agree. The result schema does not.
- `numeric_avg_overflow_1/_2` go from wrong to engine error, and `numeric_sum_overflow_1/_2` go from missed error to error raised. DuckDB 2.0 raises on DECIMAL(38) `SUM` overflow.
- Four held-out cases go from engine error to agree.

The backend's version check is unaffected by DuckDB 2.0's "agent mode", which starts when `AI_AGENT` or `CLAUDECODE` is set. That banner goes to standard error, and `-json` output is unchanged.

## Limits

- DuckDB is not BigQuery, and the reference is not BigQuery either: it runs in America/Los_Angeles and has analyzer options BigQuery lacks. An agreement shows the shipped path returns the reference's rows. A `wrong` here is a lead for a refusal or a fix, never a BigQuery counterexample on its own.
- Most in-scope cases are refused (2,273 of 3,716, led by `CORRESPONDING`/`BY NAME` set operations, JSON literals, `UNNEST` and `LIKE ANY`). Refusals are the backend working as designed, and the rate measures its coverage, not its faithfulness.
- The scope reuses the fixture crate's heuristics (BigQuery feature list, type-word scan, table references by word). They are flags, not facts about BigQuery.
- Loading BIGNUMERIC, RANGE, JSON and collated tables is refused rather than approximated, so cases that read them are not measured.
- Localisation is a best guess. `translation` means the default run was reproduced and neither a decoder, the driver's zone nor the optimizer explains the difference. It also covers DuckDB function semantics behind a translated name. Engine errors are reported at the execution stage even when the cause is a translation DuckDB cannot run.
- The integer allowances hide width differences: overflow behaviour is measured only where a case expects an overflow error.
- `CAST(... AS VARCHAR)` text is the independent decoder for scalars. Nested values are read through the same `to_json` text in both decoders, so a nested decoding fault is not localised.
- The sample baseline (`tests/googlesql_expected_results/sample-baseline.tsv`) is asserted only on DuckDB `v1.5.6`. Another version prints the differences and does not fail.
- Measured on Windows only.
