# GoogleSQL conformance of the reference evaluator

This page covers the conformance score of `kumosql-eval`, the pure-Rust reference evaluator. Each query of the GoogleSQL compliance tests runs against the tables of its file. The result is compared, typed, with the result Google's reference implementation prints. The Rust work continues the archived Python [evaluator benchmark](upstream/docs/evals/googlesql-conformance.md) (issue #306). The scores below are new Rust baselines. They are not comparable with the Python figures.

Other GoogleSQL scores are kept separate. The BigQuery-to-DuckDB translation backend (#307) and type inference (#305) use the same fixtures under their own split schemes.

Everything runs on the caller's machine. The scorer starts no process and opens no network connection. Without the environment variables below it writes no file. It reads only the checked-in sample, the checkout you name and its own baseline.

## Running

```sh
# Offline, part of the default workspace tests: the checked-in sample (10 upstream files),
# negative controls, minimized regressions and the baseline checks for the sample.
cargo test -p kumosql-eval --test googlesql_conformance

# Opt-in full run on a local google/googlesql checkout at the pin. It prints the report
# and fails on any difference from the baseline.
KUMOSQL_GOOGLESQL_CHECKOUT=/path/to/googlesql \
  cargo test -p kumosql-eval --test googlesql_conformance full_checkout -- --ignored --nocapture

# Replay cases with full diagnostics: SQL, tables read, expected text, actual rows and outcome.
# Without KUMOSQL_GOOGLESQL_CHECKOUT this replays from the offline sample.
KUMOSQL_GOOGLESQL_CHECKOUT=/path/to/googlesql KUMOSQL_CONFORMANCE_CASES='rand/different_columns' \
  cargo test -p kumosql-eval --test googlesql_conformance replay -- --ignored --nocapture
```

| Variable | Effect |
| --- | --- |
| `KUMOSQL_GOOGLESQL_CHECKOUT` | The checkout's root or its `testdata` directory. It is verified against the pinned manifest by [`kumosql-googlesql-fixtures`](../crates/kumosql-googlesql-fixtures/README.md), which also documents how to fetch it. |
| `KUMOSQL_CONFORMANCE_CASES` | For `replay`, a comma-separated list of case IDs or `*` patterns. `numeric/*` selects cases, and a pattern without `/` such as `analytic_*` selects files. |
| `KUMOSQL_CONFORMANCE_REPORT=PATH` | For `full_checkout`, also writes a JSON report with totals, families, exclusions and one entry per scored case to `PATH`. |
| `KUMOSQL_CONFORMANCE_BLESS=1` | For `full_checkout`, rewrites `crates/kumosql-eval/tests/conformance/baseline.tsv` instead of checking it. Review the diff before you commit it. |
| `KUMOSQL_CONFORMANCE_TIMEOUT_MS` | The per-case time limit. The default is 10,000 ms. |

The full run takes a few seconds in a debug build. The code is in `crates/kumosql-eval/tests/googlesql_conformance.rs` and `crates/kumosql-eval/tests/conformance/`. It uses the existing path dev-dependency on the unpublished fixture crate. The published evaluator excludes the scorer and its baseline.

## Source, scope and splits

| | |
| --- | --- |
| Source | `googlesql/compliance/testdata/*.test` in [google/googlesql](https://github.com/google/googlesql) at `d82db99a923a46571f543a13899dc791a7b6f743`, 285 files and 12,062 cases, Apache-2.0 |
| Reader | `kumosql-googlesql-fixtures` (#304). It provides case IDs (`<file stem>/<name>`), typed values, the classification and splits. |
| Split | `Scheme::Conformance`: a file is held out when `int(sha256("googlesql-conformance:" + stem), 16) % 4 == 0`. That gives 200 development and 85 held-out files. |
| Scored subset | Cases whose primary reason is `eligible_rows` or `eligible_error`: 4,938 cases, 3,563 development and 1,375 held-out |

Every case is in exactly one denominator. A case outside the scored subset is reported as `excluded:<reason>` with the fixture crate's primary reason:

| Excluded reason | Development | Held-out |
| --- | ---: | ---: |
| `non_bigquery_feature` | 2,643 | 1,609 |
| `non_bigquery_type` | 674 | 439 |
| `not_a_query` | 372 | 347 |
| `unsupported_encoding` | 293 | 30 |
| `query_parameters` | 185 | 81 |
| `proto_or_enum` | 146 | 61 |
| `nondeterministic` | 120 | 123 |
| `malformed` | 1 | 0 |

This scored subset is not the archived "claimed" subset of 4,748 cases. The two subsets differ in three ways:

- Query parameters are excluded because the scorer cannot build them independently. The Python tool evaluated them with the engine under test.
- Cases that read a table of a non-BigQuery type are scored and reported as `skipped`. They are not excluded.
- The fixture crate's rules apply. See its README for the differences from the archived readers.

### Exposure

The Python work examined the public held-out files, so `Scheme::Conformance` is marked tuned on test (`Scheme::exposure()`). The first Rust run at `ac3c4c6` included those files. A rerun at `56d8921` after #332 changed only one development case. The held-out figures describe this corpus and cannot estimate performance on unseen queries.

The report gives the held-out score with and without overlap labels. `shared_sql` marks a held-out case whose SQL, with whitespace collapsed, also appears in a development file. `related_file_split` marks the files `analytic_sum` (development) and `analytic_sum_2` (held-out).

## How a case is scored

1. **Inputs.** Each table is rebuilt from the printed rows of its `[prepare_database]` block, as decoded by the fixture crate. The preparation SQL is never run, and the evaluator is not used to build an input. Printed types and values are converted without approximation. If a table holds a value or type the evaluator cannot represent exactly, the table is refused with a reason. Examples are INT32, UINT32, UINT64, FLOAT, PROTO, ENUM, RANGE, digits below microseconds, a leap second, and an array with a NULL element (BigQuery cannot store one). A case that reads a refused table is `skipped:input_unconvertible`. A table whose preparation SQL mentions `COLLATE` is refused too, because the printed rows lose the column's collation. A case that reads a prepared function, graph, view or constant is `skipped:uses_prepared_object`.
2. **Run.** The unchanged case SQL goes through `kumosql_eval::evaluate` on its own thread, with a 256 MB stack and the time limit. The time zone is the case's or file's `default_time_zone`, or else `America/Los_Angeles`, the compliance driver's default. The clock is fixed at 2026-01-01T00:00:00Z. A panic is caught and recorded.
3. **Compare.** The expected text is read with its types and order markers and compared with the result as follows.

### Comparison rules

| Part | Rule |
| --- | --- |
| Columns | Same count and the same names, exactly and case-sensitively. An anonymous column must stay anonymous. |
| Types | The same type, including STRUCT field names and nested types. If no value in a header `ARRAY<>` column carried an element type, the column matches any array type and is counted as a type wildcard. |
| Value table | `ARRAY<T>[...]` (a value table) must be a value table. A `SELECT AS STRUCT` result prints like ordinary rows, so the evaluator's single STRUCT column is unwrapped. This loses nothing the reference prints. |
| Rows | `known order` compares as a list, and anything else as a multiset with multiplicities. |
| Nested arrays | Each array follows its own marker. An array printed without a marker has fewer than two elements. |
| NULL | NULL equals only NULL. Its type is checked through the column type. Zero rows, one NULL row and two NULL rows are three different answers. |
| FLOAT64 | NaN equals NaN, and `0` equals `-0`. Other values must be equal or at most 4 units in the last place apart. |
| NUMERIC, BIGNUMERIC | The same decimal value. Trailing zeros are normalised. |
| Other scalars | Equal after exact conversion: integers, BOOL, STRING, BYTES, DATE, TIME, DATETIME, TIMESTAMP (microseconds) and INTERVAL (months, days and microseconds, kept apart). |
| Errors | An expected `ERROR: generic::<code>` matches an evaluator error with the same code. `AnalysisError` is `invalid_argument` and `RuntimeError` is `out_of_range`. Messages are not compared. |

These rules apply only to compliance scoring. The stricter [equivalence contract](equivalence-contract.md) never tolerates a difference in the last place and treats errors more strictly. The allowances below are not contract semantics:

| Allowance | Why | Visibility |
| --- | --- | --- |
| FLOAT64 within 4 ULPs | The reference prints rounded doubles, and summation order differs between engines. The archived scorer used the same bound. | Counted as `exact_ulp` and listed by case in the baseline (24 cases) |
| Header `ARRAY<>` wildcard | The printed type has no element type to check | Counted per case (`type_wildcards`) |
| Error code only | Messages are implementation text | `error_code_differs` when the codes differ |
| `divergence:null_array_element` | The GoogleSQL reference returns arrays with NULL elements, which BigQuery refuses to write. The evaluator raises BigQuery's error. | Applies only when the evaluator raises exactly that error and the expected rows hold such an array. It is never counted exact. |

### Outcomes

| Outcome | Meaning | Wrong answer? |
| --- | --- | --- |
| `exact` | Same schema and rows, or an error with the same code (`exact_error`). Includes `exact_ulp`. | |
| `disagreement:<kind>` | `rows`, `row_count`, `row_order`, `column_type`, `column_name`, `column_count`, `value_table`, or `rows_instead_of_error` | yes |
| `unexpected_error` | The evaluator raised an analysis or runtime error where rows are expected | yes |
| `error_code_differs` | Both raised an error, with different codes | yes |
| `crash` | The evaluator panicked | yes |
| `timeout` | No answer within the time limit | separate |
| `divergence:null_array_element` | The documented BigQuery divergence above | separate |
| `refusal` | The evaluator declined (`EvalFailure::Unsupported`) | no |
| `undetermined` | The evaluator flagged its rows as depending on an undetermined choice, and they match when order is ignored. If they do not match, the case is a disagreement. | no, never exact |
| `skipped:<reason>` | In scope, but the inputs cannot be built independently | no |
| `excluded:<reason>` | Outside the scored subset | not scored |

## Baseline (2026-12-12)

The baseline uses the Rust evaluator from `56d8921` (workspace version 0.3.0) on the pinned checkout.

| Split | Scored | Exact | Disagreement | Unexpected error | Crash | Divergence | Refusal | Undetermined | Skipped |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Development | 3,563 | 1,739 (48.8%) | 23 | 62 | 0 | 38 | 913 | 85 | 703 |
| Held-out (first Rust run) | 1,375 | 603 (43.9%) | 0 | 0 | 0 | 14 | 382 | 12 | 364 |
| Held-out, no overlap labels | 1,357 | 589 (43.4%) | 0 | 0 | 0 | 14 | 382 | 12 | 360 |
| Offline sample (development) | 77 | 67 (87.0%) | 0 | 0 | 0 | 0 | 5 | 0 | 5 |

There were no timeouts and no error-code differences. Exact answers include 83 development and 23 held-out expected errors, and 24 development matches within 4 ULPs. Skipped cases total 1,067: 993 are `input_unconvertible` (mostly INT32 and UINT64 columns) and 74 are `uses_prepared_object`. The most frequent refusals are `EXCEPT ALL` and `INTERSECT ALL` (281), `COLLATE` (106 plus 19 in `ORDER BY`), `CAST ... FORMAT` (71), RANGE (40), the typed JSON array functions and approximate aggregates. The full report prints the counts by family and split, the exclusions, and the most frequent refusal and skip messages.

The file [`baseline.tsv`](../crates/kumosql-eval/tests/conformance/baseline.tsv) records, for every file, the split, case count, scored count and exact count. It also records the outcome of every scored case that is not a plain exact match. A case missing from that listing was exact. The opt-in full run fails on any difference in either direction, including:

- a new wrong answer;
- a case that moves from exact to refused, skipped or undetermined;
- a changed denominator;
- a file that was not scored;
- an improvement, so the record stays exact.

The offline test applies the same check to the sample's files, so a default `cargo test` already catches regressions there.

## Open disagreements with the reference

The follow-up issues cover [statistical precision and overflow](https://github.com/wojoe-444/KumoSQL-Rust/issues/333) (9 cases), [BIGNUMERIC signatures](https://github.com/wojoe-444/KumoSQL-Rust/issues/334) (56), [volatile function evaluation](https://github.com/wojoe-444/KumoSQL-Rust/issues/335) (9), [pipe results and windows](https://github.com/wojoe-444/KumoSQL-Rust/issues/336) (8) and [literal NULL operands](https://github.com/wojoe-444/KumoSQL-Rust/issues/337) (3).

All 85 disagreements with the GoogleSQL reference are in development files. Each group has a minimized synthetic regression in `tests/conformance/regressions.rs`, scored through the same pipeline. Each regression records the evaluator's outcome today. When a fix changes an outcome, update the regression, the baseline and this table together.

| Group | Cases | Outcome | Example | Regression |
| --- | ---: | --- | --- | --- |
| VAR, STDDEV, COVAR and CORR reject BIGNUMERIC ("No matching signature") | 52 | unexpected error | `stat_aggregation/var_pop_bignumeric_same_values` | `var_pop_accepts_bignumeric` |
| PERCENTILE_CONT and PERCENTILE_DISC reject BIGNUMERIC | 4 | unexpected error | `analytic_percentile_cont/analytic_percentile_cont_bignumeric` | `percentile_cont_accepts_bignumeric` |
| Window functions in pipe `WHERE` and `ORDER BY` rejected | 5 | unexpected error | `pipe_operators/pipe_window_in_where` | `pipe_where_with_a_window_function` |
| `QUALIFY RANK() OVER (ORDER BY SUM(i))` after `GROUP BY` rejected | 1 | unexpected error | `qualify/qualify_group_by` | `qualify_ranks_by_an_aggregate` |
| `RAND()` returns the same value on every call (`RAND() = RAND()` is TRUE) | 6 | disagreement | `rand/different_columns` | `rand_calls_are_independent` |
| `GENERATE_UUID()` returns the same value on every row (`COUNT(DISTINCT ...)` over 3 rows is 1) | 3 | disagreement | `generate_uuid/different_rows` | `generate_uuid_per_row` |
| CORR with a constant argument returns 0, not NaN, and the extreme negative slope gives NaN, not -1 | 3 | disagreement | `analytic_stat_aggregation/analytic_stats_double_column_corr_return_nan_value_1` | `corr_with_a_constant_is_nan` |
| VAR and STDDEV of NUMERIC lose precision (0 instead of 0.0025) | 4 | disagreement | `stat_aggregation/var_pop_numeric_high_prec_values` | `var_pop_numeric_keeps_precision` |
| STDDEV of FLOAT64 overflows to `inf` at 2.2e304 | 2 | disagreement | `stat_aggregation/stddev_pop_double_extreme` | `stddev_pop_double_does_not_overflow` |
| `NOT NULL`, `1 + NULL` with a literal NULL operand return NULL; the reference reports `invalid_argument` | 3 | disagreement | `logical_functions/logical_not_null` | `not_of_a_literal_null` |
| Pipe `FROM UNNEST(...)` and a scalar value-table subquery are not value tables | 2 | disagreement | `pipe_syntax/from_unnest` | `pipe_from_unnest_is_a_value_table` |

The first run also found a subtraction overflow in `analytic_numeric_range_window_frames/numeric_range_window_asc_with_special_values_17`. After #332, all 27 cases in that file match. The minimized regression `numeric_range_frame_at_the_limits` requires the expected rows in every build profile.

The literal-NULL operand rule is checked by GoogleSQL's analyzer. No live BigQuery run confirms whether BigQuery applies it, so that group stays a disagreement and is not reclassified as a divergence.

Three findings of the first run were scorer artifacts and were fixed in the scorer, not hidden:

- The collation tables lose `COLLATE 'und:ci'` in their printed rows, which caused 14 held-out disagreements.
- A view and a constant were read as missing tables, which caused 3 unexpected errors.
- 52 cases hit the NULL-array-element divergence.

Each fix has a regression: `column_collation_is_not_in_the_printed_rows`, `a_prepared_view_is_not_a_table` and `null_array_element_divergence`.

## Negative controls

These run offline in the default tests:

- **Comparator controls.** A lost duplicate (top level and inside an unknown-order array) and the same row count with other multiplicities must be disagreements. So must a wrong type on an empty result (FLOAT64 or NUMERIC for INT64, a renamed STRUCT field, a column name differing in case, a lost alias), and a wrong NULL (NULL against 0, 0 against NULL, a missing NULL row, a typed NULL of another type, an empty array against a NULL array). The controls also cover a reversed known order, a NaN against a number, `inf` against `f64::MAX`, the ULP bound (4 matches, 5 does not) and NUMERIC precision.
- **Broken engines on the real sample.** Three wrappers around the evaluator break its answers: one drops a duplicate row, one changes the column type of an empty result, and one swaps a NULL and a value. Every case of the sample that the real evaluator gets exactly right and the wrapper changes must then score as a wrong answer. Each wrapper must change at least one such case.
- **Classification controls.** These cover refusal, unexpected error, equal and different error codes, rows instead of an error, undetermined and still-wrong undetermined results. A sleeping engine must be recorded as a timeout and a panicking engine as a crash.
- **Baseline controls.** An exact case changed to skipped or wrong, and a dropped case, must each be reported as a difference.

## Privacy and diagnostics

Detailed diagnostics come only from public fixture text (the upstream compliance files) or the synthetic regressions. That covers the SQL, expected text, actual rows, refusal messages and difference summaries. The scorer reads no other data and sends nothing anywhere. Reports go to standard output, or to the path you give in `KUMOSQL_CONFORMANCE_REPORT`.

## Limits

- An exact answer matches Google's reference implementation on the case's data, not BigQuery. No live BigQuery run backs these scores.
- Skipped and refused cases show where the evaluator or the independent input path stops. They are not counted as passes, and the large `skipped` count is mostly INT32 and UINT64 tables, which BigQuery lacks.
- The `COLLATE` and prepared-object checks are word scans of the preparation SQL and the case SQL. They err toward skipping. In the baseline, 36 cases are skipped because a table they read mentions `COLLATE`. Eight of them, in `like` and `grouping` files, were exact before the check was added.
- Undetermined results are never exact. A different but permitted choice of the evaluator is not distinguished from a wrong one unless the rows still match with order ignored.
- The Python work used the held-out split for tuning. Subsequent Rust runs reuse the same public cases.
